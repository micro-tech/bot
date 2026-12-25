//! Cobble-jr as a fourth Helix backend (task 426, v1 + v2).
//!
//! The web UI picker offers server, desktop, gemini — and cobble-jr.
//! Cobble-jr is a *dispatch* backend, not an LLM: a chat request picked
//! for cobble-jr is posted to the chat hub, Cobble jr (the Muse agent)
//! does the work, and the answer comes back into the Helix UI.
//!
//! Flow (v1):
//! 1. The picker lists cobble-jr (`src/io/web_server/mod.rs`
//!    `build_backend_list`); the chat handler routes `llm == "cobble-jr"`
//!    to bus topic `cobblejr` (`route_llm_to_bus_topic`).
//! 2. The dispatch listener (`main.rs`, topic `cobblejr`) posts the task
//!    to the hub `general` room via the existing `mcp__chat__chat_send`
//!    path (`reply::send_reply`, chunked, 150 ms pacing, retry-once),
//!    authenticated by chat-mcp's own on-machine hub token. No new
//!    secret. The body carries the correlation tag (below) on its first
//!    line, so the tag always lands in chunk 1.
//! 3. The listener immediately acks in the UI ("Dispatched to Cobble jr
//!    ..."), retiring the in-flight entry — the working dot clears
//!    because the work is now async, not because it finished.
//!
//! Flow (v2):
//! 4. The return watcher long-polls the dedicated `cobblejr-results`
//!    room with `mcp__chat__chat_watch` (60 s waits, `since` cursor
//!    persisted in the store file). A reply whose body echoes a tag for
//!    an outstanding task is published to the `cpu` bus as an
//!    `llm_response` with the same correlation id, and the CPU-Forwarder
//!    delivers it to the web UI as an `llm_output` from cobble-jr.
//!    Replies with no tag, an unknown tag, an empty body after the tag
//!    is stripped, or a sender other than cobble-jr are ignored and
//!    logged (strict match — general-room chatter can never fake an
//!    answer, and neither can a stray post in the results room).
//! 5. Outstanding tasks live in a durable file-backed store
//!    (`<runtime_dir>/cobblejr/outstanding.json`), NOT the web
//!    server's in-flight map (which reaps entries after a 5-minute
//!    TTL). A task that has waited 2 h with no reply gets one
//!    "still awaiting" note in the UI — and is NEVER auto-failed on
//!    timeout. Cobble jr answers in minutes to hours; a timeout here
//!    would be a lie.
//!
//! Correlation tag (the whole protocol — see `docs/cobblejr-backend.md`):
//! `[cobblejr:task:<id>]` where `<id>` is the bus correlation id (a
//! millisecond timestamp, unique per chat request). The dispatch carries
//! it; the reply must echo it as its first line. Hub messages have no
//! threading, so the tag is the only link between a task and its answer.
//!
//! Guardrails (task 426.7, enforced by construction + tests):
//! - Cobble-jr NEVER enters `BACKEND_LADDER` / `pick_healthy_backend`
//!   (`src/tools/subagent_tool.rs`): there is no `LLMBackend::CobbleJr`
//!   variant and `parse_backend("cobble-jr")` still errors. The UI path
//!   never touches `spawn_subagent` — it is pure bus routing.
//! - An explicit cobble-jr choice fails LOUDLY (a distinct error naming
//!   the task id lands in the UI) or waits — it never silently falls
//!   back to another backend, especially for finance jobs.
//! - Cobble-jr is never the implicit default: the empty-`llm` fallback
//!   takes the FIRST backend in the list, and cobble-jr is appended
//!   last, so only an explicit pick dispatches to the hub.
//! - Routines stay out of scope: `normalize_backend` still accepts only
//!   local_ollama | lan_ollama | gemini | grok | auto, and a routine
//!   naming cobble-jr gets "Unknown backend 'cobble-jr'" — acceptable
//!   and documented, not a bug.
//!
//! This module is deliberately sync/blocking on its MCP calls
//! (`try_execute` bridges to the MCP runtime with `block_in_place`,
//! and `send_reply` sleeps between chunks). Callers run the dispatch
//! and the watcher poll from `spawn_blocking` (dispatch) or a plain
//! tokio task (watcher, whose only blocking call is the bounded
//! `chat_watch` long-poll).

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::bus::Message;
use crate::chat_command::ChatMessage;

/// Picker id the web UI sends (`llm: "cobble-jr"`).
pub const PICKER_ID: &str = "cobble-jr";
/// Bus topic the chat handler routes cobble-jr requests to.
pub const BUS_TOPIC: &str = "cobblejr";
/// Hub room dispatches are posted to (the pickup cron watches it).
pub const DISPATCH_ROOM: &str = "general";
/// Hub room replies must land in (dedicated — see module docs).
pub const RESULTS_ROOM: &str = "cobblejr-results";
/// `chat_watch` long-poll wait per call (under the 150 s MCP bridge
/// timeout, so a quiet room costs one call a minute, not a hang).
pub const WATCH_TIMEOUT_SECS: u64 = 60;
/// A task waiting this long with no reply gets one "still awaiting"
/// note in the UI — and is never auto-failed.
pub const STALE_NOTE_AFTER_MS: u64 = 2 * 60 * 60 * 1000;
/// Dispatch chunk budget (hub cap is 8 KB; same default as
/// `[chat_command] chunk_bytes`).
pub const DISPATCH_CHUNK_BYTES: usize = 7500;
/// Expected sender of a reply in the results room (hub stamps the
/// sender from the token name).
pub const REPLY_SENDER: &str = "cobble-jr";
/// Reply-watchdog ack deadline (task 481): no reply within this window
/// after a dispatch (or the one resend) triggers the next watchdog
/// step. Overridable for drills via HELIX_COBBLEJR_ACK_SECS.
pub const ACK_DEADLINE_MS: u64 = 30 * 60 * 1000;

pub fn ack_deadline_ms() -> u64 {
    std::env::var("HELIX_COBBLEJR_ACK_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .map(|v| v * 1000)
        .unwrap_or(ACK_DEADLINE_MS)
}

// ── Correlation tag ────────────────────────────────────────────────────────

/// `task_id` → `[cobblejr:task:<id>]`.
pub fn format_tag(task_id: u64) -> String {
    format!("[cobblejr:task:{task_id}]")
}

/// First `[cobblejr:task:<digits>]` in `body`, if any. Strict: the
/// digits must be all digits and the bracket must close — a truncated
/// or hand-typed tag never matches.
pub fn extract_tag(body: &str) -> Option<u64> {
    let marker = "[cobblejr:task:";
    let start = body.find(marker)? + marker.len();
    let rest = &body[start..];
    let end = rest.find(']')?;
    let digits = &rest[..end];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Dispatch body: tag first (so chunk 1 always carries it), then the
/// addressing line the pickup cron matches on, then the reply contract,
/// then the user's prompt verbatim.
pub fn format_dispatch_body(task_id: u64, prompt: &str) -> String {
    let tag = format_tag(task_id);
    format!(
        "{tag}\nTo: cobble-jr — Helix backend task {task_id}. Do the task below, then post your answer to the hub room \"{RESULTS_ROOM}\" with this same {tag} tag as the first line of your reply.\n\n{prompt}"
    )
}

/// Drop leading lines that are exactly the tag (the reply contract
/// puts the tag first). Returns the answer text the UI shows. An
/// empty result means the reply carried no usable answer.
pub fn strip_tag_lines(body: &str, task_id: u64) -> String {
    let tag = format_tag(task_id);
    let mut lines = body.lines();
    let mut kept: Vec<&str> = Vec::new();
    let mut skipping = true;
    for line in lines.by_ref() {
        if skipping && line.trim() == tag {
            continue;
        }
        skipping = false;
        kept.push(line);
    }
    kept.join("\n").trim().to_string()
}

// ── Errors (426.8: distinct, always carrying the task id) ──────────────────

/// Dispatch failure. Every variant carries the task id, and the
/// Display text names the failure kind — a cobble-jr failure is never
/// a bare "failed" and never a silent fallback to another backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CobbleJrError {
    /// `mcp__chat__chat_send` (or `chat_read`) did not resolve — the
    /// chat-mcp server is not configured or has no tools.
    ChatToolsUnavailable { task_id: u64 },
    /// The hub answered the health probe with an error (or not at
    /// all): the dispatch never left this box.
    HubUnreachable { task_id: u64 },
    /// The post itself failed after `send_reply`'s retry. The hub may
    /// hold a partial dispatch — the detail says so.
    DispatchFailed { task_id: u64, detail: String },
}

impl fmt::Display for CobbleJrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CobbleJrError::ChatToolsUnavailable { task_id } => write!(
                f,
                "cobble-jr task {task_id}: chat tools unavailable (chat-mcp not configured) — task was NOT dispatched"
            ),
            CobbleJrError::HubUnreachable { task_id } => write!(
                f,
                "cobble-jr task {task_id}: hub unreachable — task was NOT dispatched"
            ),
            CobbleJrError::DispatchFailed { task_id, detail } => write!(
                f,
                "cobble-jr task {task_id}: dispatch failed ({detail}) — check the hub {DISPATCH_ROOM} room, the post may be partial"
            ),
        }
    }
}

impl std::error::Error for CobbleJrError {}

// ── Dispatch (v1, 426.3) ───────────────────────────────────────────────────

/// Resolve the `mcp__chat__chat_watch` tool (exact name only — a
/// contains-fallback could grab the wrong long-poll surface). Resolved
/// fresh every watcher round: the MCP defs load lazily, so a
/// once-at-startup resolve could permanently disable the watcher.
pub fn resolve_watch_tool() -> Option<String> {
    crate::mcp_client::tool_definitions()
        .iter()
        .filter_map(|d| d.get("function")?.get("name")?.as_str().map(str::to_string))
        .find(|n| n == "mcp__chat__chat_watch")
}

/// Resolve the `mcp__chat__chat_health` probe tool, if offered.
fn resolve_health_tool() -> Option<String> {
    crate::mcp_client::tool_definitions()
        .iter()
        .filter_map(|d| d.get("function")?.get("name")?.as_str().map(str::to_string))
        .find(|n| n == "mcp__chat__chat_health")
}

/// Post `prompt` to the hub as a cobble-jr dispatch for `task_id`.
/// Blocking (MCP calls + chunk pacing) — call from `spawn_blocking`.
pub fn dispatch_task(task_id: u64, prompt: &str) -> Result<(), CobbleJrError> {
    let Some(tools) = crate::chat_command::resolve_chat_tools() else {
        return Err(CobbleJrError::ChatToolsUnavailable { task_id });
    };
    // Pre-flight: distinguish "hub unreachable" from "send failed".
    // A missing health tool means the server does not offer it — probe
    // skipped, not a failure.
    if let Some(health) = resolve_health_tool() {
        match crate::mcp_client::try_execute(&health, &serde_json::json!({})) {
            None => return Err(CobbleJrError::HubUnreachable { task_id }),
            Some(out) if crate::chat_command::reply::is_send_error(&out) => {
                return Err(CobbleJrError::HubUnreachable { task_id });
            }
            Some(_) => {}
        }
    }
    let body = format_dispatch_body(task_id, prompt);
    let chunks = crate::chat_command::reply::chunk_reply(&body, DISPATCH_CHUNK_BYTES);
    if crate::chat_command::reply::send_reply(&tools, DISPATCH_ROOM, &chunks) {
        Ok(())
    } else {
        Err(CobbleJrError::DispatchFailed {
            task_id,
            detail: "send failed after retry".to_string(),
        })
    }
}

// ── Outstanding-task store (v1, 426.4) ─────────────────────────────────────

/// One dispatched task, awaiting its reply. `dispatched` is false
/// between the record and the confirmed post (a sub-second window);
/// the watcher only matches tasks, and the stale-note sweep only
/// considers `dispatched` ones, so a failed dispatch can never earn
/// a "still awaiting" note for a post that never landed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutstandingTask {
    pub task_id: u64,
    pub prompt_preview: String,
    pub dispatched_at_ms: u64,
    pub dispatched: bool,
    pub noted_stale: bool,
    /// Full prompt, kept so the watchdog can resend the exact dispatch
    /// (same task id) if no reply arrives by the ack deadline.
    #[serde(default)]
    pub prompt: String,
    /// Last time the dispatch was (re)sent; the ack deadline runs from
    /// here. 0 on pre-watchdog records = use dispatched_at_ms.
    #[serde(default)]
    pub last_sent_at_ms: u64,
    /// Watchdog resends so far. Hard cap 1: resend once, then
    /// troubleshoot and report — never spam the hub, never fall back.
    #[serde(default)]
    pub resends: u32,
    /// Troubleshoot report already sent for this task (once only).
    #[serde(default)]
    pub troubleshoot_noted: bool,
}

/// How a store load went. Missing and corrupt are distinguished for
/// logging, but the caller treats both the same way: start empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreLoad {
    Missing,
    Corrupt,
    Loaded,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StoreFile {
    #[serde(default)]
    last_seen_id: i64,
    #[serde(default)]
    tasks: HashMap<u64, OutstandingTask>,
}

/// Durable dispatched-awaiting-reply record. Lives at
/// `<runtime_dir>/cobblejr/outstanding.json` so restarts keep both
/// the outstanding tasks and the results-room cursor.
pub struct OutstandingStore {
    path: PathBuf,
    tasks: HashMap<u64, OutstandingTask>,
    last_seen_id: i64,
}

impl OutstandingStore {
    pub fn store_path(runtime_dir: &Path) -> PathBuf {
        runtime_dir.join("cobblejr").join("outstanding.json")
    }

    pub fn load(runtime_dir: &Path) -> (Self, StoreLoad) {
        let path = Self::store_path(runtime_dir);
        let (file, load) = match std::fs::read_to_string(&path) {
            Err(_) => (StoreFile::default(), StoreLoad::Missing),
            Ok(s) => match serde_json::from_str::<StoreFile>(&s) {
                Ok(f) => (f, StoreLoad::Loaded),
                Err(_) => (StoreFile::default(), StoreLoad::Corrupt),
            },
        };
        (
            Self {
                path,
                tasks: file.tasks,
                last_seen_id: file.last_seen_id,
            },
            load,
        )
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = StoreFile {
            last_seen_id: self.last_seen_id,
            tasks: self.tasks.clone(),
        };
        std::fs::write(&self.path, serde_json::to_string_pretty(&file)?)
    }

    pub fn record(&mut self, task: OutstandingTask) {
        self.tasks.insert(task.task_id, task);
    }

    /// Drop a task that never dispatched (post failed): nothing is
    /// awaiting, so nothing may ever match or earn a stale note.
    pub fn remove(&mut self, task_id: u64) -> Option<OutstandingTask> {
        self.tasks.remove(&task_id)
    }

    pub fn mark_dispatched(&mut self, task_id: u64) {
        if let Some(t) = self.tasks.get_mut(&task_id) {
            t.dispatched = true;
        }
    }

    pub fn mark_answered(&mut self, task_id: u64) -> Option<OutstandingTask> {
        self.tasks.remove(&task_id)
    }

    pub fn is_outstanding(&self, task_id: u64) -> bool {
        self.tasks.contains_key(&task_id)
    }

    pub fn outstanding_count(&self) -> usize {
        self.tasks.len()
    }

    /// Dispatched tasks older than the stale threshold with no note
    /// sent yet. The caller publishes one note per id and calls
    /// `mark_noted` — a task earns at most one stale note.
    pub fn stale_unnoted(&self, now_ms: u64) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .tasks
            .values()
            .filter(|t| {
                t.dispatched
                    && !t.noted_stale
                    && now_ms.saturating_sub(t.dispatched_at_ms) >= STALE_NOTE_AFTER_MS
            })
            .map(|t| t.task_id)
            .collect();
        ids.sort_unstable();
        ids
    }

    pub fn mark_noted(&mut self, task_id: u64) {
        if let Some(t) = self.tasks.get_mut(&task_id) {
            t.noted_stale = true;
        }
    }

    /// Watchdog step 1: dispatched, never resent, ack deadline passed
    /// with no reply. Returns (task_id, prompt) to resend once with the
    /// SAME id so a late original reply still matches and duplicate
    /// work is recognisable by id.
    pub fn watchdog_resend_due(&self, now_ms: u64) -> Vec<(u64, String)> {
        let mut due: Vec<(u64, String)> = self
            .tasks
            .values()
            .filter(|t| {
                t.dispatched
                    && t.resends == 0
                    && !t.prompt.is_empty()
                    && now_ms.saturating_sub(t.last_sent_at_ms.max(t.dispatched_at_ms))
                        >= ack_deadline_ms()
            })
            .map(|t| (t.task_id, t.prompt.clone()))
            .collect();
        due.sort_unstable();
        due
    }

    pub fn mark_resent(&mut self, task_id: u64, now_ms: u64) {
        if let Some(t) = self.tasks.get_mut(&task_id) {
            t.resends += 1;
            t.last_sent_at_ms = now_ms;
        }
    }

    /// Watchdog step 2: resent once, another ack deadline passed, still
    /// no reply, no troubleshoot report yet.
    pub fn watchdog_troubleshoot_due(&self, now_ms: u64) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .tasks
            .values()
            .filter(|t| {
                t.dispatched
                    && t.resends >= 1
                    && !t.troubleshoot_noted
                    && now_ms.saturating_sub(t.last_sent_at_ms.max(t.dispatched_at_ms))
                        >= ack_deadline_ms()
            })
            .map(|t| t.task_id)
            .collect();
        ids.sort_unstable();
        ids
    }

    pub fn mark_troubleshoot_noted(&mut self, task_id: u64) {
        if let Some(t) = self.tasks.get_mut(&task_id) {
            t.troubleshoot_noted = true;
        }
    }

    pub fn last_seen_id(&self) -> i64 {
        self.last_seen_id
    }

    pub fn set_last_seen_id(&mut self, id: i64) {
        if id > self.last_seen_id {
            self.last_seen_id = id;
        }
    }
}

/// Handle one `chat_request` bus message for topic `cobblejr`
/// (426.3). Blocking — call from `spawn_blocking`. Records the task,
/// dispatches, then either marks it dispatched and acks in the UI, or
/// removes the record and reports the distinct error in the UI.
/// Nothing here ever falls back to another backend.
pub fn handle_dispatch(
    task_id: u64,
    prompt: &str,
    store: &Arc<Mutex<OutstandingStore>>,
    bus: &Arc<crate::bus::Bus>,
) {
    let preview: String = prompt.chars().take(200).collect();
    {
        let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
        guard.record(OutstandingTask {
            task_id,
            prompt_preview: preview,
            dispatched_at_ms: crate::utils::now_ms(),
            dispatched: false,
            noted_stale: false,
            prompt: prompt.to_string(),
            last_sent_at_ms: crate::utils::now_ms(),
            resends: 0,
            troubleshoot_noted: false,
        });
        let _ = guard.save();
    }
    let outcome = dispatch_task(task_id, prompt);
    let (text, ok) = match &outcome {
        Ok(()) => (
            format!(
                "Dispatched to Cobble jr (task {task_id}). The job is running on the hub now — I will post the answer here when it arrives. That can take minutes to hours; nothing will time out."
            ),
            true,
        ),
        Err(e) => (e.to_string(), false),
    };
    {
        let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
        if ok {
            guard.mark_dispatched(task_id);
        } else {
            guard.remove(task_id);
        }
        let _ = guard.save();
    }
    publish_llm_response(bus, "cobblejr", task_id, &text);
}

static SHARED_STORE: std::sync::OnceLock<Arc<Mutex<OutstandingStore>>> = std::sync::OnceLock::new();

/// Main registers the one outstanding store here so spawn_subagent
/// (Major Cobble jr, task 481) dispatches into the same store the
/// return watcher and reply watchdog already sweep.
pub fn set_shared_store(store: Arc<Mutex<OutstandingStore>>) {
    let _ = SHARED_STORE.set(store);
}

/// Dispatch a Major Cobble jr buildout order over the hub: record it
/// outstanding (watchdog armed), post it, mark dispatched. Blocking —
/// call from spawn_blocking. Cobble-jr ONLY: any failure is returned
/// loudly with the task id; there is no fallback backend.
pub fn dispatch_major(task_id: u64, prompt: &str) -> Result<(), CobbleJrError> {
    let Some(store) = SHARED_STORE.get() else {
        return Err(CobbleJrError::ChatToolsUnavailable { task_id });
    };
    let framed = format!(
        "Major Cobble jr (Army Corps of Engineers) buildout order. Everything buildout runs through Cobble jr: do this build, verify with tests/evidence, report back with the PR link and drill owed.\n\n{prompt}"
    );
    {
        let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
        guard.record(OutstandingTask {
            task_id,
            prompt_preview: prompt.chars().take(200).collect(),
            dispatched_at_ms: crate::utils::now_ms(),
            dispatched: false,
            noted_stale: false,
            prompt: framed.clone(),
            last_sent_at_ms: crate::utils::now_ms(),
            resends: 0,
            troubleshoot_noted: false,
        });
        let _ = guard.save();
    }
    let outcome = dispatch_task(task_id, &framed);
    let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
    if outcome.is_ok() {
        guard.mark_dispatched(task_id);
    } else {
        guard.remove(task_id);
    }
    let _ = guard.save();
    outcome
}

/// Hub health for the watchdog troubleshoot report: Some(true/false)
/// when the probe tool exists, None when chat-mcp offers no probe.
pub fn hub_health() -> Option<bool> {
    let health = resolve_health_tool()?;
    match crate::mcp_client::try_execute(&health, &serde_json::json!({})) {
        None => Some(false),
        Some(out) => Some(!crate::chat_command::reply::is_send_error(&out)),
    }
}

/// Publish an `llm_response` to the `cpu` topic; the CPU-Forwarder
/// delivers it to the web UI as an `llm_output` from `from`.
pub fn publish_llm_response(bus: &Arc<crate::bus::Bus>, from: &str, task_id: u64, text: &str) {
    let _ = bus.publish(Message {
        to: "cpu".to_string(),
        from: from.to_string(),
        data: serde_json::json!({
            "type": "llm_response",
            "msg": text,
            "correlation_id": task_id,
        })
        .to_string(),
        timestamp: crate::utils::now_ms(),
    });
}

// ── Return watcher (v2, 426.5) ─────────────────────────────────────────────

/// Pure reply match (426.9): a results-room message is an answer only
/// when it is FROM cobble-jr, carries a tag for an outstanding task,
/// and has answer text left after the tag lines are stripped. Anything
/// else returns None — the caller logs and ignores it.
pub fn match_reply(msg: &ChatMessage, store: &OutstandingStore) -> Option<(u64, String)> {
    if !msg.sender.eq_ignore_ascii_case(REPLY_SENDER) {
        return None;
    }
    let task_id = extract_tag(&msg.body)?;
    if !store.is_outstanding(task_id) {
        return None;
    }
    let answer = strip_tag_lines(&msg.body, task_id);
    if answer.is_empty() {
        return None;
    }
    Some((task_id, answer))
}

/// One watcher poll: long-poll the results room from `since`, match
/// replies against the store, and report what happened. Blocking
/// (bounded `chat_watch` call) — the caller runs it in a tokio task;
/// `try_execute` bridges with `block_in_place`.
/// Returns (matched answers, new cursor, error). On error the cursor
/// is unchanged — the next poll retries the same window, so no reply
/// is ever skipped past.
pub fn poll_results_once(
    watch_tool: &str,
    since: i64,
    store: &OutstandingStore,
) -> (Vec<(u64, String)>, i64, Option<String>) {
    let out = crate::mcp_client::try_execute(
        watch_tool,
        &serde_json::json!({"room": RESULTS_ROOM, "since": since, "timeout_secs": WATCH_TIMEOUT_SECS}),
    );
    let Some(out) = out else {
        return (
            Vec::new(),
            since,
            Some("chat_watch returned nothing (chat-mcp unavailable)".to_string()),
        );
    };
    if crate::chat_command::reply::is_send_error(&out) {
        return (Vec::new(), since, Some(format!("chat_watch error: {out}")));
    }
    let messages = crate::chat_command::parse_messages(&out);
    let mut matched = Vec::new();
    let mut cursor = since;
    for msg in &messages {
        if msg.id > cursor {
            cursor = msg.id;
        }
        match match_reply(msg, store) {
            Some((task_id, answer)) => matched.push((task_id, answer)),
            None => {
                // Strict match: untagged, unknown-tag, wrong-sender, or
                // empty replies are ignored, not errors — but logged so
                // a misconfigured Muse side is visible.
                if extract_tag(&msg.body).is_some() {
                    log::warn!(
                        "cobble-jr watcher: ignoring results-room message {} (sender={}) — tag not outstanding or empty answer",
                        msg.id,
                        msg.sender
                    );
                }
            }
        }
    }
    (matched, cursor, None)
}

/// Seed the results-room cursor to the room's latest id (no replay of
/// old posts on first run). Returns None when the rooms tool is
/// unavailable or unparseable — the caller then starts from 0 and
/// relies on strict tag matching to ignore old posts.
pub fn seed_results_cursor() -> Option<i64> {
    let rooms_tool = crate::mcp_client::tool_definitions()
        .iter()
        .filter_map(|d| d.get("function")?.get("name")?.as_str().map(str::to_string))
        .find(|n| n == "mcp__chat__chat_rooms")?;
    let out = crate::mcp_client::try_execute(&rooms_tool, &serde_json::json!({}))?;
    match crate::chat_command::parse_rooms_latest(&out, RESULTS_ROOM) {
        Some(latest) => Some(latest.unwrap_or(0)),
        None => {
            log::warn!("cobble-jr watcher: chat_rooms output unparseable, cannot seed cursor");
            None
        }
    }
}

/// One watcher iteration, run by the spawned watcher task in main.rs:
/// resolve the watch tool, poll once, deliver matched answers to the
/// UI, send at most one stale note per overdue task. Returns the new
/// cursor (persisted by the caller). The MCP call itself is the only
/// blocking part. When the watch tool does not resolve (chat-mcp not
/// configured), the iteration is a no-op that logs once per round and
/// retries next round — the watcher never dies on a missing server.
pub fn run_watcher_iteration(
    store: &Arc<Mutex<OutstandingStore>>,
    bus: &Arc<crate::bus::Bus>,
    now_ms: u64,
) -> i64 {
    let since = {
        let guard = store.lock().unwrap_or_else(|e| e.into_inner());
        guard.last_seen_id()
    };
    let Some(watch_tool) = resolve_watch_tool() else {
        log::warn!(
            "cobble-jr watcher: chat_watch tool not offered (chat-mcp not configured); retrying next round"
        );
        return since;
    };
    let snapshot = {
        let guard = store.lock().unwrap_or_else(|e| e.into_inner());
        // Cheap read-only clone of the match inputs: the store is small
        // (one entry per outstanding task).
        OutstandingStore {
            path: guard.path.clone(),
            tasks: guard.tasks.clone(),
            last_seen_id: guard.last_seen_id,
        }
    };
    let (matched, cursor, error) = poll_results_once(&watch_tool, since, &snapshot);
    if let Some(e) = error {
        log::warn!("cobble-jr watcher: poll failed ({e}); cursor unchanged, retrying next round");
        return since;
    }
    let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
    if cursor > guard.last_seen_id() {
        guard.set_last_seen_id(cursor);
    }
    for (task_id, answer) in matched {
        if guard.mark_answered(task_id).is_some() {
            publish_llm_response(bus, "cobblejr", task_id, &answer);
            log::info!("cobble-jr watcher: delivered answer for task {task_id}");
        }
    }
    // Reply watchdog (task 481), step 2 first (a task cannot be both):
    // resent once + another silent ack deadline -> troubleshoot report.
    // The task stays outstanding; nothing fails, nothing falls back.
    for task_id in guard.watchdog_troubleshoot_due(now_ms) {
        let health = match hub_health() {
            Some(true) => "hub health probe OK (dispatch path alive; reply side is the suspect)",
            Some(false) => "hub health probe FAILED (hub or chat-mcp unreachable)",
            None => "no hub health probe offered by chat-mcp",
        };
        publish_llm_response(
            bus,
            "cobblejr",
            task_id,
            &format!(
                "cobble-jr task {task_id}: reply watchdog — no reply after the original dispatch and one resend (same task id). Troubleshoot: {health}; results room {RESULTS_ROOM} watcher is polling; task stays outstanding, NOT failed and NOT rerouted to another backend. Check the hub {DISPATCH_ROOM} room for the tagged post and whether Cobble jr picked it up."
            ),
        );
        guard.mark_troubleshoot_noted(task_id);
        log::warn!("cobble-jr watchdog: troubleshoot report sent for task {task_id} ({health})");
    }
    let _ = guard.save();
    // Step 1: ack deadline passed, never resent -> resend ONCE, same
    // task id, exact prompt. Blocking MCP send; drop the lock first.
    let resend_due = guard.watchdog_resend_due(now_ms);
    drop(guard);
    for (task_id, prompt) in resend_due {
        let body = format!(
            "WATCHDOG RESEND of cobble-jr task {task_id} — same task id, idempotent: if the original is already being worked, do not start duplicate work; just reply with the tag when done.\n\n{prompt}"
        );
        match dispatch_task(task_id, &body) {
            Ok(()) => {
                let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
                guard.mark_resent(task_id, now_ms);
                let _ = guard.save();
                publish_llm_response(
                    bus,
                    "cobblejr",
                    task_id,
                    &format!(
                        "cobble-jr task {task_id}: reply watchdog — no reply by the ack deadline, resent once with the same task id. Still awaiting; no fallback backend used."
                    ),
                );
                log::warn!("cobble-jr watchdog: resent task {task_id} once (same id)");
            }
            Err(e) => {
                // Resend itself failed: count it so we do not loop, and
                // let step 2 troubleshoot on the next deadline.
                let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
                guard.mark_resent(task_id, now_ms);
                let _ = guard.save();
                log::error!("cobble-jr watchdog: resend of task {task_id} failed: {e}");
            }
        }
    }
    let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
    for task_id in guard.stale_unnoted(now_ms) {
        publish_llm_response(
            bus,
            "cobblejr",
            task_id,
            &format!(
                "cobble-jr task {task_id}: still awaiting a reply after 2 hours. Your task is still queued with Cobble jr — nothing has failed and nothing timed out."
            ),
        );
        guard.mark_noted(task_id);
        log::info!("cobble-jr watcher: sent 2h still-awaiting note for task {task_id}");
    }
    let _ = guard.save();
    guard.last_seen_id()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_command::ChatMessage;

    fn test_store() -> OutstandingStore {
        OutstandingStore {
            path: PathBuf::from("/nonexistent/cobblejr/outstanding.json"),
            tasks: HashMap::new(),
            last_seen_id: 0,
        }
    }

    fn outstanding(id: u64) -> OutstandingTask {
        OutstandingTask {
            task_id: id,
            prompt_preview: "test".to_string(),
            dispatched_at_ms: 1_000,
            dispatched: true,
            noted_stale: false,
            prompt: "do the build".to_string(),
            last_sent_at_ms: 1_000,
            resends: 0,
            troubleshoot_noted: false,
        }
    }

    #[test]
    fn tag_round_trip() {
        assert_eq!(format_tag(1796347238123), "[cobblejr:task:1796347238123]");
        assert_eq!(
            extract_tag("[cobblejr:task:1796347238123]\nTo: cobble-jr"),
            Some(1796347238123)
        );
        assert_eq!(extract_tag("no tag here"), None);
        assert_eq!(extract_tag("[cobblejr:task:]"), None);
        assert_eq!(extract_tag("[cobblejr:task:abc]"), None);
        assert_eq!(extract_tag("[cobblejr:task:12"), None);
        assert_eq!(extract_tag("[cobblejr:task:12x]"), None);
        // Tag need not be first — the reply contract puts it first, but
        // extraction scans the whole body.
        assert_eq!(extract_tag("hello\n[cobblejr:task:7] world"), Some(7));
    }

    #[test]
    fn dispatch_body_carries_tag_first_and_reply_contract() {
        let body = format_dispatch_body(42, "summarize the inbox");
        assert!(body.starts_with("[cobblejr:task:42]\n"));
        assert!(body.contains("cobble-jr"));
        assert!(body.contains(RESULTS_ROOM));
        assert!(body.contains("[cobblejr:task:42]"));
        assert!(body.contains("summarize the inbox"));
    }

    #[test]
    fn strip_tag_lines_keeps_answer() {
        assert_eq!(
            strip_tag_lines("[cobblejr:task:42]\nThe answer is 7.", 42),
            "The answer is 7."
        );
        assert_eq!(strip_tag_lines("[cobblejr:task:42]", 42), "");
        assert_eq!(
            strip_tag_lines("No tag line\njust text", 42),
            "No tag line\njust text"
        );
    }

    #[test]
    fn error_display_always_carries_task_id() {
        let e = CobbleJrError::ChatToolsUnavailable { task_id: 99 };
        assert!(e.to_string().contains("99"));
        assert!(e.to_string().contains("NOT dispatched"));
        let e = CobbleJrError::HubUnreachable { task_id: 99 };
        assert!(e.to_string().contains("99"));
        let e = CobbleJrError::DispatchFailed {
            task_id: 99,
            detail: "send failed after retry".to_string(),
        };
        assert!(e.to_string().contains("99"));
        assert_ne!(
            CobbleJrError::HubUnreachable { task_id: 1 }.to_string(),
            CobbleJrError::DispatchFailed {
                task_id: 1,
                detail: "x".to_string()
            }
            .to_string(),
            "hub-unreachable and dispatch-failed must be distinct errors"
        );
    }

    #[test]
    fn match_reply_accepts_only_tagged_outstanding_from_cobble_jr() {
        let mut store = test_store();
        store.record(outstanding(42));
        let good = ChatMessage {
            id: 10,
            sender: "cobble-jr".to_string(),
            body: "[cobblejr:task:42]\nThe answer is 7.".to_string(),
        };
        assert_eq!(
            match_reply(&good, &store),
            Some((42, "The answer is 7.".to_string()))
        );
        // Wrong sender: ignored even with a valid tag.
        let wrong_sender = ChatMessage {
            id: 11,
            sender: "john".to_string(),
            body: "[cobblejr:task:42]\nThe answer is 7.".to_string(),
        };
        assert_eq!(match_reply(&wrong_sender, &store), None);
        // Unknown tag: ignored.
        let unknown = ChatMessage {
            id: 12,
            sender: "cobble-jr".to_string(),
            body: "[cobblejr:task:43]\nThe answer is 7.".to_string(),
        };
        assert_eq!(match_reply(&unknown, &store), None);
        // No tag: ignored.
        let untagged = ChatMessage {
            id: 13,
            sender: "cobble-jr".to_string(),
            body: "The answer is 7.".to_string(),
        };
        assert_eq!(match_reply(&untagged, &store), None);
        // Tag only, no answer text: ignored (task stays outstanding).
        let empty = ChatMessage {
            id: 14,
            sender: "cobble-jr".to_string(),
            body: "[cobblejr:task:42]".to_string(),
        };
        assert_eq!(match_reply(&empty, &store), None);
    }

    #[test]
    fn store_stale_note_fires_once_after_two_hours() {
        let mut store = test_store();
        store.record(outstanding(42));
        // 1 h 59 m: not stale yet.
        assert!(store.stale_unnoted(1_000 + 119 * 60 * 1000).is_empty());
        // Exactly 2 h: stale.
        assert_eq!(store.stale_unnoted(1_000 + 2 * 60 * 60 * 1000), vec![42]);
        store.mark_noted(42);
        // Noted: never again, even much later.
        assert!(store.stale_unnoted(1_000 + 48 * 60 * 60 * 1000).is_empty());
        // Undispatched tasks never earn a stale note.
        let mut pending = outstanding(43);
        pending.dispatched = false;
        store.record(pending);
        assert!(store.stale_unnoted(1_000 + 48 * 60 * 60 * 1000).is_empty());
    }

    #[test]
    fn watchdog_resends_once_then_troubleshoots() {
        let mut store = test_store();
        store.record(outstanding(42));
        let t0 = 1_000;
        // Before the ack deadline: quiet.
        assert!(
            store
                .watchdog_resend_due(t0 + ACK_DEADLINE_MS - 1)
                .is_empty()
        );
        // At the deadline: resend due, same id, exact prompt.
        assert_eq!(
            store.watchdog_resend_due(t0 + ACK_DEADLINE_MS),
            vec![(42, "do the build".to_string())]
        );
        store.mark_resent(42, t0 + ACK_DEADLINE_MS);
        // Never a second resend.
        assert!(
            store
                .watchdog_resend_due(t0 + 10 * ACK_DEADLINE_MS)
                .is_empty()
        );
        // Troubleshoot only after another silent deadline, once.
        assert!(
            store
                .watchdog_troubleshoot_due(t0 + 2 * ACK_DEADLINE_MS - 1)
                .is_empty()
        );
        assert_eq!(
            store.watchdog_troubleshoot_due(t0 + 2 * ACK_DEADLINE_MS),
            vec![42]
        );
        store.mark_troubleshoot_noted(42);
        assert!(
            store
                .watchdog_troubleshoot_due(t0 + 10 * ACK_DEADLINE_MS)
                .is_empty()
        );
        // Answered tasks leave the watchdog entirely.
        store.mark_answered(42);
        assert!(
            store
                .watchdog_resend_due(t0 + 10 * ACK_DEADLINE_MS)
                .is_empty()
        );
    }

    #[test]
    fn store_save_load_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "helix-cobblejr-store-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = OutstandingStore::load(&dir).0;
        store.record(outstanding(42));
        store.set_last_seen_id(77);
        store.save().unwrap();
        let (reloaded, load) = OutstandingStore::load(&dir);
        assert_eq!(load, StoreLoad::Loaded);
        assert!(reloaded.is_outstanding(42));
        assert_eq!(reloaded.last_seen_id(), 77);
        // Corrupt file starts empty, never crashes.
        std::fs::write(OutstandingStore::store_path(&dir), "not json").unwrap();
        let (empty, load) = OutstandingStore::load(&dir);
        assert_eq!(load, StoreLoad::Corrupt);
        assert_eq!(empty.outstanding_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
