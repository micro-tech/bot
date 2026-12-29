//! Durable execution log: append-only JSONL record of agent runs,
//! steps, tool calls, and sub-agent lifecycle.
//!
//! Why: before this, execution state lived in memory (RuntimeTrace),
//! in the pruned sub-agent registry snapshot (last 10 finished), or
//! in free-text logs. A crash mid-run left no structured answer to
//! "what was running, what step was it on, which tool call never
//! returned". This log is that answer, and the self-improve loop
//! reads it back as trace evidence (`self_improve::trace_reader`).
//!
//! Layout: `<runtime_dir>/exec_log.jsonl`, one JSON object per line,
//! appended and `sync_data`-flushed per record so a power loss loses
//! at most the record being written. History is never rewritten; the
//! only mutation is size rotation (past `MAX_LOG_BYTES` the file is
//! renamed to `exec_log.1.jsonl`, one generation kept, so the log
//! cannot eat the workspace disk quota).
//!
//! Metadata-only, by construction (task 265 policy): records carry
//! names, ids, arg KEYS, counts, lengths, durations, and outcomes —
//! never tool arg values, tool results, prompts, or message bodies.
//! The one content field is the sub-agent `task_summary`, which is
//! the same 120-char truncation the registry already persists.
//!
//! Crash model: the writer appends whole lines under a process-wide
//! lock, but a crash can still tear the final line. Readers skip and
//! count unparseable lines instead of failing. A run/sub-agent/tool
//! call with a start record and no matching finish record is
//! "unfinished" — `scan_unfinished` is the crash-resume scan main.rs
//! runs at startup. It reports; it never auto-resumes or replays
//! work (replaying a half-finished tool call could double-send mail
//! or double-write files — resumption is John's call).
//!
//! Global helpers are best-effort and no-op until `set_runtime_dir`
//! is called at startup, so unit tests and bus-less binaries never
//! write into the CWD, and a bad disk never breaks a tool call.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// File name under the runtime dir.
pub const LOG_FILE_NAME: &str = "exec_log.jsonl";
/// Rotate (rename to `.1`) once the log passes this size. One
/// generation kept: bounded disk, recent history preserved.
pub const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
/// Readers only scan this tail of the file, so a huge log cannot
/// stall startup or a status call. Records older than the window
/// are invisible to the scan (flagged via `truncated_head`).
pub const READ_TAIL_BYTES: u64 = 8 * 1024 * 1024;
/// Record schema version written to every line.
pub const SCHEMA_VERSION: u32 = 1;

/// What happened. Serialized snake_case; unknown future kinds parse
/// as `Unknown` instead of corrupting the read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecEventKind {
    RunStarted,
    RunFinished,
    Step,
    ToolCallStarted,
    ToolCallFinished,
    SubagentSpawned,
    SubagentFinished,
    #[serde(other)]
    Unknown,
}

/// One JSONL line. All payload fields are optional and omitted when
/// absent, so each kind carries only what it means.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecRecord {
    /// Schema version (`SCHEMA_VERSION`).
    #[serde(default)]
    pub v: u32,
    /// Unix milliseconds when the event happened.
    pub ts_ms: u64,
    /// Per-process monotonic sequence; orders same-millisecond
    /// records within one boot. Resets on restart (pid differs).
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub pid: u32,
    pub kind: ExecEventKind,
    /// Owning agent run, when known. Tool calls outside a tracked
    /// run (slash commands, web ops) carry `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Run source (run_started): e.g. "runtime_loop".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Step number within the run (step events).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u32>,
    /// Step label (step events): planner decision kind, never text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Tool name (tool call events).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Unique id pairing a tool_call_started with its finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Argument KEYS only (tool_call_started) — never values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arg_keys: Vec<String>,
    /// Outcome (finishes): "ok", "blocked", "unknown_tool",
    /// "halted", "completed", ... — a class, never error text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Tool result length in bytes (tool_call_finished).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_hint: Option<String>,
    /// 120-char task truncation, same as the registry persists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<String>,
    /// Sub-agent terminal status (subagent_finished).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Total steps (run_finished) / budget (run_started).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<u32>,
}

impl ExecRecord {
    fn new(kind: ExecEventKind) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        Self {
            v: SCHEMA_VERSION,
            ts_ms: crate::utils::now_ms(),
            seq: SEQ.fetch_add(1, Ordering::Relaxed),
            pid: std::process::id(),
            kind,
            run_id: None,
            source: None,
            step: None,
            label: None,
            tool: None,
            call_id: None,
            arg_keys: Vec::new(),
            outcome: None,
            duration_ms: None,
            result_bytes: None,
            subagent_id: None,
            backend: None,
            role_hint: None,
            task_summary: None,
            status: None,
            steps: None,
        }
    }
}

/// Append-only writer bound to one log path. The global helpers use
/// one of these under the runtime dir; tests use explicit paths.
///
/// Task 498 (audit H4): the open handle and byte count are cached
/// behind a mutex, so an append is write + `sync_data` only — no
/// per-record `create_dir_all`, metadata stat, or open/close. Records
/// and durability are unchanged; rotation is driven by the cached
/// byte count (seeded from metadata on first open). A write error
/// drops the cache so the next append reopens from disk state.
pub struct ExecLog {
    path: PathBuf,
    max_bytes: u64,
    state: Mutex<Option<CachedAppend>>,
}

struct CachedAppend {
    file: std::fs::File,
    bytes: u64,
}

impl ExecLog {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            max_bytes: MAX_LOG_BYTES,
            state: Mutex::new(None),
        }
    }

    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record as a single JSON line and flush it to disk
    /// (`sync_data`) before returning — durability is the point.
    /// Rotates first when the file is already past the size cap.
    pub fn append(&self, record: &ExecRecord) -> std::io::Result<()> {
        let mut line = serde_json::to_string(record)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Rotate before writing when the cached count is past the cap
        // (same trigger point as the old per-append stat: the record
        // that crosses the cap lands in the old file, the next one
        // starts the new generation).
        if state.as_ref().is_some_and(|c| c.bytes >= self.max_bytes) {
            *state = None;
            self.rotate_file();
        }
        if state.is_none() {
            *state = Some(self.open_cached()?);
        }
        let cached = state.as_mut().expect("cache just filled");
        let result = cached
            .file
            .write_all(line.as_bytes())
            .and_then(|()| cached.file.sync_data());
        match result {
            Ok(()) => {
                cached.bytes += line.len() as u64;
                Ok(())
            }
            Err(e) => {
                // Drop the handle: next append reopens and reseeds the
                // byte count from disk, so a torn state self-heals.
                *state = None;
                Err(e)
            }
        }
    }

    /// First open (or reopen after rotation/error): create parent
    /// dirs, rotate an already-oversized file, open append, seed the
    /// byte count from metadata. This is the only append path that
    /// stats or creates directories.
    fn open_cached(&self) -> std::io::Result<CachedAppend> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let existing = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if existing >= self.max_bytes {
            self.rotate_file();
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(CachedAppend { file, bytes })
    }

    /// Rename to `<name>.1.jsonl` (replacing the old generation).
    /// Best-effort: a failed rotation just means appends continue in
    /// the oversized file, never a lost record. Caller must have
    /// dropped the cached handle first (Windows cannot rename an
    /// open file).
    fn rotate_file(&self) {
        let rotated = self.path.with_extension("1.jsonl");
        if let Err(e) = std::fs::rename(&self.path, &rotated) {
            log::warn!("exec_log: rotation failed: {e}");
        }
    }
}

// ── Global best-effort helpers ──────────────────────────────────────
// Same set_runtime_dir pattern as self_improve / subagent_registry,
// except no CWD fallback: unset means disabled.

static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();
static TEST_RUNTIME_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
tokio::task_local! {
    /// Tracked run owning the current async task, for attributing
    /// tool calls made through `tools::execute` (which has no
    /// run_id parameter). Task-local, not a global stack: concurrent
    /// runs can never misattribute each other's calls. Work that
    /// hops to `spawn_blocking` or a fresh `tokio::spawn` loses the
    /// attribution and logs unattributed — still recorded, still
    /// visible to the dangling-call scan.
    static CURRENT_RUN: String;
}

/// Set at startup from main.rs. First call wins.
pub fn set_runtime_dir(dir: PathBuf) {
    crate::tool_log::set_runtime_dir(dir.clone());
    let _ = RUNTIME_DIR.set(dir);
}

/// Test override for the runtime dir. Pass `None` to clear. Tests
/// using it must serialize (the override is process-global).
#[cfg(test)]
pub fn set_runtime_dir_for_tests(dir: Option<PathBuf>) {
    *TEST_RUNTIME_DIR.lock().unwrap() = dir;
}

fn runtime_dir() -> Option<PathBuf> {
    if let Some(d) = TEST_RUNTIME_DIR.lock().unwrap().clone() {
        return Some(d);
    }
    RUNTIME_DIR.get().cloned()
}

/// Log path under a runtime dir.
pub fn log_path(rt_dir: &Path) -> PathBuf {
    rt_dir.join(LOG_FILE_NAME)
}

/// The live log path, if a runtime dir is known.
pub fn current_log_path() -> Option<PathBuf> {
    runtime_dir().map(|d| log_path(&d))
}

/// Append via the global log. No-op without a runtime dir; write
/// failures are logged and swallowed — the log must never break the
/// work it records.
fn append_global(record: &ExecRecord) {
    let Some(path) = current_log_path() else {
        return;
    };
    // Task 498: reuse one ExecLog so its cached handle survives
    // across records (the old code built a fresh writer per record,
    // paying create_dir_all + stat + open + close every time). The
    // path check keeps test runtime-dir overrides correct.
    static GLOBAL_LOG: Mutex<Option<ExecLog>> = Mutex::new(None);
    let mut guard = GLOBAL_LOG.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_none_or(|log| log.path() != path) {
        *guard = Some(ExecLog::new(path));
    }
    if let Err(e) = guard.as_ref().expect("log just set").append(record) {
        log::warn!("exec_log: append failed: {e}");
    }
}

/// Fresh run id.
pub fn new_run_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Run `fut` with `run_id` as the tracked run for tool/sub-agent
/// attribution inside it. Nested scopes shadow outer ones.
pub async fn scoped_run<F: std::future::Future>(run_id: String, fut: F) -> F::Output {
    CURRENT_RUN.scope(run_id, fut).await
}

/// Tracked run owning the current task, if any.
pub fn current_run() -> Option<String> {
    CURRENT_RUN.try_with(|r| r.clone()).ok()
}

pub fn log_run_started(run_id: &str, source: &str, max_steps: u32) {
    let mut r = ExecRecord::new(ExecEventKind::RunStarted);
    r.run_id = Some(run_id.to_string());
    r.source = Some(source.to_string());
    r.steps = Some(max_steps);
    append_global(&r);
}

pub fn log_run_finished(run_id: &str, outcome: &str, steps: u32) {
    let mut r = ExecRecord::new(ExecEventKind::RunFinished);
    r.run_id = Some(run_id.to_string());
    r.outcome = Some(outcome.to_string());
    r.steps = Some(steps);
    append_global(&r);
}

pub fn log_step(run_id: &str, step: u32, label: &str) {
    let mut r = ExecRecord::new(ExecEventKind::Step);
    r.run_id = Some(run_id.to_string());
    r.step = Some(step);
    r.label = Some(label.to_string());
    append_global(&r);
}

/// Log a tool call about to execute; returns the call id to pair
/// with `log_tool_finished`. Arg keys only — values never recorded.
pub fn log_tool_started(tool: &str, args: &serde_json::Value) -> String {
    let call_id = uuid::Uuid::new_v4().to_string();
    let mut r = ExecRecord::new(ExecEventKind::ToolCallStarted);
    r.run_id = current_run();
    r.tool = Some(tool.to_string());
    r.call_id = Some(call_id.clone());
    r.arg_keys = args
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    append_global(&r);
    call_id
}

pub fn log_tool_finished(
    call_id: &str,
    tool: &str,
    outcome: &str,
    duration_ms: u64,
    result_bytes: usize,
) {
    let mut r = ExecRecord::new(ExecEventKind::ToolCallFinished);
    r.run_id = current_run();
    r.tool = Some(tool.to_string());
    r.call_id = Some(call_id.to_string());
    r.outcome = Some(outcome.to_string());
    r.duration_ms = Some(duration_ms);
    r.result_bytes = Some(result_bytes);
    append_global(&r);
}

pub fn log_subagent_spawned(id: &str, backend: &str, role_hint: &str, task_summary: &str) {
    let mut r = ExecRecord::new(ExecEventKind::SubagentSpawned);
    r.run_id = current_run();
    r.subagent_id = Some(id.to_string());
    r.backend = Some(backend.to_string());
    r.role_hint = Some(role_hint.to_string());
    r.task_summary = Some(task_summary.to_string());
    append_global(&r);
}

pub fn log_subagent_finished(id: &str, status: &str) {
    let mut r = ExecRecord::new(ExecEventKind::SubagentFinished);
    r.run_id = current_run();
    r.subagent_id = Some(id.to_string());
    r.status = Some(status.to_string());
    append_global(&r);
}

// ── Reader + crash-resume scan ──────────────────────────────────────

/// Outcome of reading a log file (tail window).
#[derive(Debug, Clone, Default)]
pub struct ReadOutcome {
    pub records: Vec<ExecRecord>,
    /// Lines that did not parse (torn final write, corruption).
    /// Skipped, never fatal.
    pub corrupt_lines: usize,
    /// True when the file was larger than the read window and older
    /// records were not scanned.
    pub truncated_head: bool,
}

/// Read and parse the tail of a log file. Missing file reads as
/// empty (first boot is not an error).
pub fn read_records(path: &Path) -> ReadOutcome {
    read_records_tail(path, READ_TAIL_BYTES)
}

pub fn read_records_tail(path: &Path, tail_bytes: u64) -> ReadOutcome {
    let Ok(mut file) = std::fs::File::open(path) else {
        return ReadOutcome::default();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let truncated_head = len > tail_bytes;
    let start = len.saturating_sub(tail_bytes);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return ReadOutcome::default();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return ReadOutcome::default();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if truncated_head && !lines.is_empty() {
        // The window may start mid-line; that fragment is not a
        // corrupt record, just drop it.
        lines.remove(0);
    }
    let mut out = ReadOutcome {
        truncated_head,
        ..Default::default()
    };
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<ExecRecord>(line) {
            Ok(rec) => out.records.push(rec),
            Err(_) => out.corrupt_lines += 1,
        }
    }
    out
}

/// A run that started and never finished (crash, kill, power loss).
#[derive(Debug, Clone, PartialEq)]
pub struct UnfinishedRun {
    pub run_id: String,
    pub source: Option<String>,
    pub started_at_ms: u64,
    pub last_event_at_ms: u64,
    /// Highest step number seen, if any step was logged.
    pub last_step: Option<u32>,
    pub steps_logged: usize,
    pub tool_calls_started: usize,
    pub tool_calls_finished: usize,
}

/// A sub-agent spawned and never finished.
#[derive(Debug, Clone, PartialEq)]
pub struct UnfinishedSubagent {
    pub subagent_id: String,
    pub backend: Option<String>,
    pub role_hint: Option<String>,
    pub task_summary: Option<String>,
    pub spawned_at_ms: u64,
}

/// A tool call that started and never returned — the prime suspect
/// when a run died mid-step.
#[derive(Debug, Clone, PartialEq)]
pub struct DanglingToolCall {
    pub call_id: String,
    pub tool: Option<String>,
    pub run_id: Option<String>,
    pub started_at_ms: u64,
}

/// Everything the crash-resume scan found still open.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnfinishedScan {
    pub runs: Vec<UnfinishedRun>,
    pub subagents: Vec<UnfinishedSubagent>,
    pub dangling_tool_calls: Vec<DanglingToolCall>,
    pub corrupt_lines: usize,
    pub truncated_head: bool,
}

impl UnfinishedScan {
    pub fn is_clean(&self) -> bool {
        self.runs.is_empty() && self.subagents.is_empty() && self.dangling_tool_calls.is_empty()
    }

    /// One metadata-only summary line for the startup log.
    pub fn summary_line(&self) -> String {
        format!(
            "exec_log: crash-resume scan: {} unfinished run(s), {} unfinished sub-agent(s), {} dangling tool call(s), {} corrupt line(s){}",
            self.runs.len(),
            self.subagents.len(),
            self.dangling_tool_calls.len(),
            self.corrupt_lines,
            if self.truncated_head {
                " (tail window only)"
            } else {
                ""
            }
        )
    }
}

/// Scan parsed records for starts without matching finishes.
/// Pure: the same records always yield the same scan.
pub fn scan_unfinished(read: &ReadOutcome) -> UnfinishedScan {
    let mut runs: BTreeMap<String, UnfinishedRun> = BTreeMap::new();
    let mut subagents: BTreeMap<String, UnfinishedSubagent> = BTreeMap::new();
    let mut calls: BTreeMap<String, DanglingToolCall> = BTreeMap::new();

    for rec in &read.records {
        match rec.kind {
            ExecEventKind::RunStarted => {
                if let Some(id) = &rec.run_id {
                    runs.entry(id.clone()).or_insert(UnfinishedRun {
                        run_id: id.clone(),
                        source: rec.source.clone(),
                        started_at_ms: rec.ts_ms,
                        last_event_at_ms: rec.ts_ms,
                        last_step: None,
                        steps_logged: 0,
                        tool_calls_started: 0,
                        tool_calls_finished: 0,
                    });
                }
            }
            ExecEventKind::RunFinished => {
                if let Some(id) = &rec.run_id {
                    runs.remove(id);
                }
            }
            ExecEventKind::Step => {
                if let Some(run) = rec.run_id.as_ref().and_then(|id| runs.get_mut(id)) {
                    run.steps_logged += 1;
                    run.last_step = match (run.last_step, rec.step) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    run.last_event_at_ms = run.last_event_at_ms.max(rec.ts_ms);
                }
            }
            ExecEventKind::ToolCallStarted => {
                if let Some(call_id) = &rec.call_id {
                    calls.insert(
                        call_id.clone(),
                        DanglingToolCall {
                            call_id: call_id.clone(),
                            tool: rec.tool.clone(),
                            run_id: rec.run_id.clone(),
                            started_at_ms: rec.ts_ms,
                        },
                    );
                }
                if let Some(run) = rec.run_id.as_ref().and_then(|id| runs.get_mut(id)) {
                    run.tool_calls_started += 1;
                    run.last_event_at_ms = run.last_event_at_ms.max(rec.ts_ms);
                }
            }
            ExecEventKind::ToolCallFinished => {
                if let Some(call_id) = &rec.call_id {
                    calls.remove(call_id);
                }
                if let Some(run) = rec.run_id.as_ref().and_then(|id| runs.get_mut(id)) {
                    run.tool_calls_finished += 1;
                    run.last_event_at_ms = run.last_event_at_ms.max(rec.ts_ms);
                }
            }
            ExecEventKind::SubagentSpawned => {
                if let Some(id) = &rec.subagent_id {
                    subagents.entry(id.clone()).or_insert(UnfinishedSubagent {
                        subagent_id: id.clone(),
                        backend: rec.backend.clone(),
                        role_hint: rec.role_hint.clone(),
                        task_summary: rec.task_summary.clone(),
                        spawned_at_ms: rec.ts_ms,
                    });
                }
            }
            ExecEventKind::SubagentFinished => {
                if let Some(id) = &rec.subagent_id {
                    subagents.remove(id);
                }
            }
            ExecEventKind::Unknown => {}
        }
    }

    let mut runs: Vec<UnfinishedRun> = runs.into_values().collect();
    runs.sort_by_key(|r| r.started_at_ms);
    let mut subagents: Vec<UnfinishedSubagent> = subagents.into_values().collect();
    subagents.sort_by_key(|s| s.spawned_at_ms);
    let mut dangling: Vec<DanglingToolCall> = calls.into_values().collect();
    dangling.sort_by_key(|c| c.started_at_ms);

    UnfinishedScan {
        runs,
        subagents,
        dangling_tool_calls: dangling,
        corrupt_lines: read.corrupt_lines,
        truncated_head: read.truncated_head,
    }
}

/// Read a log file and scan it in one call (startup path).
pub fn scan_unfinished_at(path: &Path) -> UnfinishedScan {
    scan_unfinished(&read_records(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("helix-exec-log-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rec(kind: ExecEventKind, ts_ms: u64) -> ExecRecord {
        let mut r = ExecRecord::new(kind);
        r.ts_ms = ts_ms;
        r
    }

    #[test]
    fn append_then_read_round_trips_and_is_append_only() {
        let dir = tmp("roundtrip");
        let log = ExecLog::new(log_path(&dir));
        let mut a = rec(ExecEventKind::RunStarted, 100);
        a.run_id = Some("run-1".into());
        a.source = Some("runtime_loop".into());
        log.append(&a).unwrap();
        let first = std::fs::read_to_string(log.path()).unwrap();
        let mut b = rec(ExecEventKind::RunFinished, 200);
        b.run_id = Some("run-1".into());
        b.outcome = Some("completed".into());
        log.append(&b).unwrap();
        let second = std::fs::read_to_string(log.path()).unwrap();
        // Append-only: the first line is byte-identical afterwards.
        assert!(second.starts_with(&first));
        let read = read_records(log.path());
        assert_eq!(read.records.len(), 2);
        assert_eq!(read.corrupt_lines, 0);
        assert_eq!(read.records[0].run_id.as_deref(), Some("run-1"));
        assert!(scan_unfinished(&read).is_clean());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_finds_unfinished_run_subagent_and_dangling_tool() {
        let dir = tmp("unfinished");
        let log = ExecLog::new(log_path(&dir));
        let mut start = rec(ExecEventKind::RunStarted, 100);
        start.run_id = Some("run-crash".into());
        start.source = Some("runtime_loop".into());
        log.append(&start).unwrap();
        for (i, label) in ["tool_call", "tool_call", "llm_call"].iter().enumerate() {
            let mut s = rec(ExecEventKind::Step, 110 + i as u64 * 10);
            s.run_id = Some("run-crash".into());
            s.step = Some(i as u32);
            s.label = Some(label.to_string());
            log.append(&s).unwrap();
        }
        let mut tool = rec(ExecEventKind::ToolCallStarted, 150);
        tool.run_id = Some("run-crash".into());
        tool.tool = Some("run_shell".into());
        tool.call_id = Some("call-1".into());
        tool.arg_keys = vec!["command".into()];
        log.append(&tool).unwrap();
        let mut sub = rec(ExecEventKind::SubagentSpawned, 160);
        sub.subagent_id = Some("sub-1".into());
        sub.backend = Some("gemini".into());
        sub.task_summary = Some("investigate".into());
        log.append(&sub).unwrap();
        // A finished pair must NOT show up in the scan.
        let mut done = rec(ExecEventKind::SubagentSpawned, 170);
        done.subagent_id = Some("sub-2".into());
        log.append(&done).unwrap();
        let mut fin = rec(ExecEventKind::SubagentFinished, 180);
        fin.subagent_id = Some("sub-2".into());
        fin.status = Some("done".into());
        log.append(&fin).unwrap();

        let scan = scan_unfinished_at(log.path());
        assert_eq!(scan.runs.len(), 1);
        let run = &scan.runs[0];
        assert_eq!(run.run_id, "run-crash");
        assert_eq!(run.last_step, Some(2));
        assert_eq!(run.steps_logged, 3);
        assert_eq!(run.tool_calls_started, 1);
        assert_eq!(run.tool_calls_finished, 0);
        assert_eq!(scan.subagents.len(), 1);
        assert_eq!(scan.subagents[0].subagent_id, "sub-1");
        assert_eq!(scan.dangling_tool_calls.len(), 1);
        assert_eq!(
            scan.dangling_tool_calls[0].tool.as_deref(),
            Some("run_shell")
        );
        assert!(!scan.is_clean());
        assert!(scan.summary_line().contains("1 unfinished run(s)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn torn_final_line_is_counted_not_fatal() {
        let dir = tmp("torn");
        let path = log_path(&dir);
        let log = ExecLog::new(path.clone());
        let mut a = rec(ExecEventKind::RunStarted, 100);
        a.run_id = Some("run-1".into());
        log.append(&a).unwrap();
        // Simulate a crash mid-write: partial JSON, no newline.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"{\"v\":1,\"ts_ms\":200,\"kind\":\"run_fin")
            .unwrap();
        drop(f);
        let read = read_records(&path);
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.corrupt_lines, 1);
        assert_eq!(scan_unfinished(&read).runs.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_reads_empty_and_clean() {
        let dir = tmp("missing");
        let scan = scan_unfinished_at(&log_path(&dir));
        assert!(scan.is_clean());
        assert_eq!(scan.corrupt_lines, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_keeps_one_generation_and_bounds_size() {
        let dir = tmp("rotate");
        let log = ExecLog::new(log_path(&dir)).with_max_bytes(200);
        for i in 0..20 {
            let mut s = rec(ExecEventKind::Step, 100 + i);
            s.run_id = Some("run-1".into());
            s.step = Some(i as u32);
            s.label = Some("tool_call".into());
            log.append(&s).unwrap();
        }
        assert!(dir.join("exec_log.1.jsonl").exists());
        // Live file stays near the cap (cap + at most one line).
        let len = std::fs::metadata(log.path()).unwrap().len();
        assert!(len < 600, "live log should stay bounded, got {len}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_window_drops_partial_first_line_without_corrupt_count() {
        let dir = tmp("tail");
        let log = ExecLog::new(log_path(&dir));
        for i in 0..10 {
            let mut s = rec(ExecEventKind::Step, 100 + i);
            s.run_id = Some(format!("run-{i}"));
            log.append(&s).unwrap();
        }
        let full = std::fs::metadata(log.path()).unwrap().len();
        let read = read_records_tail(log.path(), full / 2);
        assert!(read.truncated_head);
        assert_eq!(read.corrupt_lines, 0);
        assert!(!read.records.is_empty() && read.records.len() < 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_future_kind_parses_as_unknown() {
        let line = r#"{"v":99,"ts_ms":1,"kind":"teleported","run_id":"r"}"#;
        let parsed: ExecRecord = serde_json::from_str(line).unwrap();
        assert_eq!(parsed.kind, ExecEventKind::Unknown);
    }

    #[test]
    fn tool_started_records_arg_keys_never_values() {
        // Serialize exactly what log_tool_started builds.
        let args = serde_json::json!({"command": "rm -rf /secret", "token": "hunter2"});
        let mut r = rec(ExecEventKind::ToolCallStarted, 100);
        r.tool = Some("run_shell".into());
        r.arg_keys = args
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        let line = serde_json::to_string(&r).unwrap();
        assert!(line.contains("command"));
        assert!(!line.contains("hunter2"));
        assert!(!line.contains("rm -rf"));
    }

    #[tokio::test]
    async fn global_helpers_noop_without_runtime_dir_and_write_with_one() {
        // Serialize against other tests touching the override.
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _g = LOCK.lock().await;
        set_runtime_dir_for_tests(None);
        // No runtime dir: must not panic and must not write to CWD.
        log_run_started("run-none", "test", 1);
        let dir = tmp("global");
        set_runtime_dir_for_tests(Some(dir.clone()));
        scoped_run("run-global".to_string(), async {
            log_run_started("run-global", "test", 5);
            log_step("run-global", 0, "tool_call");
            let call = log_tool_started("list_tools", &serde_json::json!({}));
            log_tool_finished(&call, "list_tools", "ok", 3, 42);
            log_subagent_spawned("sub-g", "ollama", "(any)", "task");
            log_subagent_finished("sub-g", "done");
            log_run_finished("run-global", "completed", 1);
        })
        .await;
        set_runtime_dir_for_tests(None);
        let read = read_records(&log_path(&dir));
        // Filter to this run: concurrent tests executing tools while
        // the override is set may add their own unattributed records.
        let mine: Vec<&ExecRecord> = read
            .records
            .iter()
            .filter(|r| r.run_id.as_deref() == Some("run-global"))
            .collect();
        assert_eq!(mine.len(), 7);
        assert!(scan_unfinished(&read).runs.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
