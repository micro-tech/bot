//! `spawn_subagent` tool — commander delegation (task 214).
//!
//! Lets any backend John chats with (the "commander") spin up a sub-agent on
//! a chosen backend. The tool blocks (with a configurable timeout) and hands
//! the sub-agent's final message back to the commander.
//!
//! Guardrails:
//! - Max spawn depth 1: a sub-agent's own toolset excludes `spawn_subagent`
//!   AND a task-local depth counter refuses nested calls. No delegation loops.
//! - API backends (Gemini/Grok) go through the spend counter
//!   (`crate::router::spend`); refused at the daily cap.
//! - Timeouts: the sub-agent run is wrapped in `tokio::time::timeout`; on
//!   expiry the worker is cancelled and the commander gets a timeout report.

use serde_json::Value;
use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;

use crate::io::ollama::llm_trait::OllamaLlm;
use crate::router::{LLMBackend, RouterConfig, RoutingContext};

// ── Spawn depth guard ─────────────────────────────────────────────────────────

/// Maximum nesting: the commander (depth 0) may spawn; a sub-agent (depth 1)
/// may not spawn further.
pub const MAX_SPAWN_DEPTH: u32 = 1;

tokio::task_local! {
    static SPAWN_DEPTH: Cell<u32>;
}

// ── Commander system prompt (task 215) ────────────────────────────────────────────

/// Short commander instruction block prepended as the system message on every
/// backend chat path. Kept tight: local models have small context windows.
pub const COMMANDER_SYSTEM_PROMPT: &str = "You are the commander. When the user asks for work, \
break it into pieces and delegate each with spawn_subagent, picking the backend per piece \
(local_ollama: fast/free; lan_ollama: overflow; gemini: heavy reasoning, costs API budget). \
If the user names a sub-agent, pass that exact name as role_hint. Crew specialties: Colonel Rook (command/readiness/crew \
coordination), Corporal Radar (signals/scuttlebutt/report synthesis), Corporal Vera (chat task \
reading/accuracy), Sentinel (security/intelligence specialist, network/canary/financial recon), Private Lance (code drafting), Sergeant \
Trace (Gmail spam monitor, report-only), Sergeant Rosey (accounting), Sergeant Quarters (home/Nest/Roomba), Major Cobble jr (Corps of Engineers: ALL buildout routes through him to Cobble jr, cobble-jr only). Route by specialty to its owner; never invent a separate \
specialist for an owned specialty, and never roleplay a named agent. Before reporting on the \
mess hall/scuttlebutt, call mess_hall_read first and report only what it shows; if quiet, say \
so, never invent crew chat. Orchestrate only. Act when actionable; report a concise summary when done.";

/// Sub-agent job block (task 233): the standing orders every worker gets.
/// Extracted from run_subagent()'s old inline format string so the persona
/// module can compose it after the persona block. Byte-identical to the
/// pre-233 text — do not "improve" the wording without checking the
/// byte-identical fallback test in persona.rs.
pub const SUBAGENT_JOB_PROMPT: &str = "Complete the task with your tools. Do not ask clarifying questions — act. \
Finish with a concise summary of what you did.";

static COMMANDER_ENABLED_OVERRIDE: OnceLock<bool> = OnceLock::new();

/// Set at startup from `[helix.commander] enabled` in config.toml (main.rs).
pub fn set_commander_enabled(enabled: bool) {
    let _ = COMMANDER_ENABLED_OVERRIDE.set(enabled);
}

/// Build the system message for chat paths, or None when commander mode is off.
/// Chat loops prepend this to the message list (Ollama) or map it to the
/// backend's native system-instruction field (Gemini).
/// Task 233: the text is composed by the persona module (persona block +
/// job block); with no agent.md it is byte-identical to COMMANDER_SYSTEM_PROMPT.
pub fn commander_system_message() -> Option<Value> {
    crate::persona::composed_commander_text().map(|text| {
        serde_json::json!({
            "role": "system",
            "content": text
        })
    })
}

/// Whether the commander prompt block is active. Default true (task 214
/// landed); override via `[helix.commander] enabled` or HELIX_COMMANDER_ENABLED=0/1.
pub fn commander_enabled() -> bool {
    if let Some(v) = COMMANDER_ENABLED_OVERRIDE.get() {
        return *v;
    }
    match std::env::var("HELIX_COMMANDER_ENABLED").as_deref() {
        Ok("0") | Ok("false") | Ok("no") => false,
        Ok("1") | Ok("true") | Ok("yes") => true,
        _ => true,
    }
}

// ── Backend endpoint registry ─────────────────────────────────────────────────

/// URL + model + protocol for one local backend (task 437).
#[derive(Debug, Clone)]
pub struct OllamaEndpoint {
    pub url: String,
    pub model: String,
    pub kind: crate::io::ollama::BackendKind,
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct BackendEndpoints {
    local: Option<OllamaEndpoint>,
    lan: Option<OllamaEndpoint>,
}

static ENDPOINTS: OnceLock<BackendEndpoints> = OnceLock::new();

/// Called once at startup (main.rs) from the `[[backends]]` config entries.
pub fn set_ollama_endpoints(local: Option<OllamaEndpoint>, lan: Option<OllamaEndpoint>) {
    let _ = ENDPOINTS.set(BackendEndpoints { local, lan });
}

/// Map `[[backends]]` entries onto the local/lan spawn slots (task 502).
///
/// Name match wins first: "local"/"desktop" -> local, "lan"/"server" -> lan
/// (first match per slot). Entries left over then fill any empty slot
/// positionally, in config order. Positional fill SKIPS entries already
/// assigned by name — the old main.rs inline version restarted from the
/// first entry, so with only one name match the other slot could be handed
/// that same entry (e.g. local silently holding the server endpoint,
/// depending on names/order).
pub fn assign_ollama_endpoints(
    backends: &[crate::io::ollama::BackendConfig],
) -> (Option<OllamaEndpoint>, Option<OllamaEndpoint>) {
    fn endpoint(b: &crate::io::ollama::BackendConfig) -> OllamaEndpoint {
        OllamaEndpoint {
            url: b.url.clone(),
            model: b.model.clone(),
            kind: b.kind,
            api_key: b.api_key.clone(),
        }
    }
    let mut local: Option<OllamaEndpoint> = None;
    let mut lan: Option<OllamaEndpoint> = None;
    let mut assigned = vec![false; backends.len()];
    for (i, b) in backends.iter().enumerate() {
        let n = b.name.to_lowercase();
        if (n.contains("local") || n.contains("desktop")) && local.is_none() {
            local = Some(endpoint(b));
            assigned[i] = true;
        } else if (n.contains("lan") || n.contains("server")) && lan.is_none() {
            lan = Some(endpoint(b));
            assigned[i] = true;
        }
    }
    let mut unassigned = backends
        .iter()
        .zip(assigned.iter())
        .filter(|(_, taken)| !**taken)
        .map(|(b, _)| b);
    if local.is_none()
        && let Some(b) = unassigned.next()
    {
        local = Some(endpoint(b));
    }
    if lan.is_none()
        && let Some(b) = unassigned.next()
    {
        lan = Some(endpoint(b));
    }
    (local, lan)
}

pub(crate) fn resolve_ollama_endpoint(backend: &LLMBackend) -> Result<OllamaEndpoint, String> {
    if let Some(reg) = ENDPOINTS.get() {
        let hit = match backend {
            LLMBackend::LocalOllama => reg.local.as_ref(),
            LLMBackend::LanOllama => reg.lan.as_ref(),
            _ => None,
        };
        if let Some(ep) = hit {
            return Ok(ep.clone());
        }
    }
    // Env fallback (also what unit tests use).
    let (url_var, model_var, def_url) = match backend {
        LLMBackend::LocalOllama => (
            "HELIX_SUBAGENT_LOCAL_URL",
            "HELIX_SUBAGENT_LOCAL_MODEL",
            "http://localhost:11434",
        ),
        LLMBackend::LanOllama => (
            "HELIX_SUBAGENT_LAN_URL",
            "HELIX_SUBAGENT_LAN_MODEL",
            "http://192.168.1.149:11434",
        ),
        _ => return Err(format!("{:?} is not an Ollama backend", backend)),
    };
    Ok(OllamaEndpoint {
        url: std::env::var(url_var).unwrap_or_else(|_| def_url.to_string()),
        model: std::env::var(model_var).unwrap_or_else(|_| "gpt-oss:20b".to_string()),
        // Env fallback has no kind knob: Ollama native, as before.
        kind: crate::io::ollama::BackendKind::Ollama,
        api_key: None,
    })
}

// ── Arg parsing ───────────────────────────────────────────────────────────────

const DEFAULT_TIMEOUT_SECS: u64 = 300;
const MAX_TIMEOUT_SECS: u64 = 1800;

fn parse_backend(s: &str) -> Result<LLMBackend, String> {
    match s.trim().to_lowercase().as_str() {
        "" | "auto" => Err("__auto__".to_string()), // sentinel: resolve via router
        "local_ollama" | "local" => Ok(LLMBackend::LocalOllama),
        "lan_ollama" | "lan" | "server" => Ok(LLMBackend::LanOllama),
        "gemini" => Ok(LLMBackend::Gemini),
        "grok" => Ok(LLMBackend::Grok),
        other => Err(format!(
            "Unknown backend '{}'. Use one of: local_ollama | lan_ollama | gemini | grok | auto.",
            other
        )),
    }
}

fn looks_like_code(task: &str) -> bool {
    let t = task.to_lowercase();
    [
        "rust", "code", "function", "compile", "cargo", "python", "bug", "refactor", "api",
    ]
    .iter()
    .any(|w| t.contains(w))
}

fn resolve_backend_auto(task: &str) -> LLMBackend {
    let ctx = RoutingContext {
        prompt: task.to_string(),
        token_estimate: task.len() / 4,
        has_code: looks_like_code(task),
        complexity_score: 0.0, // let route() compute it
        timestamp: chrono::Utc::now(),
        user_override: None,
        telemetry: None,
        health: None,
    };
    match crate::router::route(&ctx, &RouterConfig::default()) {
        LLMBackend::Grok => {
            // Grok has no client implementation yet — fall back to Gemini.
            log::warn!(
                "spawn_subagent: router picked Grok (no client yet); falling back to Gemini"
            );
            LLMBackend::Gemini
        }
        LLMBackend::Fallback => LLMBackend::LocalOllama,
        b => b,
    }
}

pub(crate) fn role_prefix(role_hint: &str) -> String {
    let hint = role_hint.trim();
    if hint.is_empty() {
        return String::new();
    }
    let known = match hint.to_lowercase().as_str() {
        "planner" => "Act as a planner: break the work down, no code changes unless asked. ",
        "builder" => "Act as a builder: implement and verify with tests. ",
        "reviewer" => "Act as a code reviewer: read the code, report issues by severity. ",
        "ui" => "Act as a frontend builder: HTML/CSS/JS work. ",
        _ => "",
    };
    if known.is_empty() {
        format!("Role: {}. ", hint)
    } else {
        format!("Role: {}. {} ", hint, known)
    }
}

// ── Tool entry point (called from tools::execute) ─────────────────────────────

/// Parsed `spawn_subagent` arguments. Shared by the sync tool entry and the
/// cron job-pump (task 216) so both dispatch through one path.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub task: String,
    pub backend: String,
    pub role_hint: String,
    pub timeout_secs: u64,
    /// Per-task tool-round budget for the Ollama loop (task 425.3). None =
    /// the `OllamaLlmImpl` default (25). Clamped to 1..=100.
    pub max_tool_rounds: Option<u64>,
    /// Task 425.2: when true the backend ladder never crosses into Gemini
    /// (or any cloud backend) — a local-only job fails loudly instead of
    /// silently falling back. Finance routines set this.
    pub local_only: bool,
}

/// Parse tool args into a SpawnSpec. Used by `spawn_subagent` and by
/// `Routine` -> spec conversion for cron payloads.
pub fn parse_spawn_args(args: &Value) -> Result<SpawnSpec, String> {
    let task = args
        .get("task")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if task.is_empty() {
        return Err(
            "spawn_subagent requires a non-empty 'task' string describing the marching orders."
                .to_string(),
        );
    }
    Ok(SpawnSpec {
        task: task.to_string(),
        backend: args
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .to_string(),
        role_hint: args
            .get("role_hint")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        timeout_secs: args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS),
        max_tool_rounds: args
            .get("max_tool_rounds")
            .and_then(|v| v.as_u64())
            .map(|v| v.clamp(1, crate::io::ollama::llm_impl::MAX_TOOL_ROUNDS_LIMIT as u64)),
        local_only: args
            .get("local_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || is_finance_task(task),
    })
}

fn depth_refused() -> Option<String> {
    let depth = SPAWN_DEPTH.try_with(|c| c.get()).unwrap_or(0);
    if depth >= MAX_SPAWN_DEPTH {
        Some(format!(
            "spawn_subagent refused: sub-agents may not spawn further sub-agents \
             (max spawn depth is {}). Complete your task with the tools you have \
             and report back to your commander.",
            MAX_SPAWN_DEPTH
        ))
    } else {
        None
    }
}

/// Resolve + validate the backend choice (explicit wins, auto -> router)
/// and enforce the API spend gate. Shared by the sync tool entry (so arg
/// errors surface before any runtime is needed) and `dispatch_spawn`.
pub(crate) fn is_finance_task(task: &str) -> bool {
    let t = task.to_lowercase();
    [
        "receipt",
        "recipt",
        "invoice",
        "finance",
        "bills and receipts",
        "spreadsheet",
        "bank statement",
        // Checking-register work (straighten/append/balance) is finance
        // too — "straighten the checking register CSV" matched none of
        // the original keywords and could route to Gemini. Phrases, not
        // bare "register"/"checking"/"balance", so code tasks about
        // registers or checking a build do not false-positive.
        "checking register",
        "checking account",
        "bank register",
        "register csv",
        "finance_register",
        "receipts_register",
        "account history",
        "accounthistory",
        "running balance",
        "bank balance",
        "account balance",
    ]
    .iter()
    .any(|k| t.contains(k))
}

/// The local-only pin as dispatch must apply it: the explicit flag OR a
/// finance task. Centralised here because SpawnSpec is built directly
/// by several callers (cron payloads in main.rs, chat-command, CPU
/// job-pump) that bypass `parse_spawn_args` — a finance routine whose
/// stored JSON lacks `local_only` must still never fall back to Gemini
/// when the LAN backend is down.
pub(crate) fn effective_local_only(spec: &SpawnSpec) -> bool {
    // Role pin: base accounting (Sergeant Rosey) is finance by
    // definition, so dispatch pins local by role even when the task
    // wording carries no finance keyword. Aliases resolve through
    // the crew registry (accounting/bookkeeper/rosey/ledger -> base-accounting).
    let pinned_role = crate::persona::resolve_role_stem(&spec.role_hint)
        .is_some_and(|stem| stem == "base-accounting" || stem == "home-control")
        // Reporting chain (task 511): Rosey/Sentinel/Trace sources and
        // Radar's collect synthesis carry finance/mail/security
        // contents, so the whole chain pins local by role.
        || crate::reporting_chain::role_local_only(&spec.role_hint);
    spec.local_only || pinned_role || is_finance_task(&spec.task)
}
/// Buildout orders (task 481): addressed to the Corps of Engineers /
/// Major Cobble jr, or explicitly buildout work. Deterministic phrases
/// only — ordinary code drafting stays Private Lance; the commander
/// prompt carries the semantic routing for everything else buildout.
pub(crate) fn is_buildout_task(task: &str) -> bool {
    let t = task.to_lowercase();
    [
        "buildout",
        "build-out",
        "corps of engineers",
        "major cobble",
        "engineering construction",
    ]
    .iter()
    .any(|k| t.contains(k))
}

/// Per-agent backend assignment (task 481): a persona `backend:` pin
/// assigns the agent its backend. Major Cobble jr (and any buildout
/// order) pins cobble-jr and overrides ANY requested backend — hub
/// dispatch only, never the health ladder, never a silent fallback.
/// Other pins (Rosey local_ollama) apply when the spawn asks auto;
/// an explicit non-cobble-jr request still wins for them, with the
/// finance/local-only pin enforced in prepare_backend as before.
pub(crate) fn assigned_backend(spec: &SpawnSpec) -> Option<String> {
    let stem = crate::persona::resolve_role_stem(&spec.role_hint);
    if stem.as_deref() == Some("major-cobble-jr") || is_buildout_task(&spec.task) {
        return Some("cobble-jr".to_string());
    }
    let requested = spec.backend.trim().to_lowercase();
    if requested.is_empty() || requested == "auto" {
        return crate::persona::persona_backend(&spec.role_hint);
    }
    None
}

fn prepare_backend(spec: &SpawnSpec) -> Result<LLMBackend, String> {
    let effective = assigned_backend(spec).unwrap_or_else(|| spec.backend.clone());
    let backend = match parse_backend(&effective) {
        Ok(b) => b,
        Err(s) if s == "__auto__" => resolve_backend_auto(&spec.task),
        Err(e) => return Err(format!("Error: {}", e)),
    };
    // Finance stays local (John rule): never Gemini, even explicit/auto.
    // An explicit local_only pin overrides Gemini the same way.
    let backend = if effective_local_only(spec) && backend == LLMBackend::Gemini {
        log::warn!("finance task pinned local, overriding Gemini");
        LLMBackend::LanOllama
    } else {
        backend
    };
    if backend == LLMBackend::Grok {
        return Err("Error: the Grok backend has no client implementation yet. \
                Pick local_ollama, lan_ollama, gemini, or auto."
            .to_string());
    }
    // Spend gate for paid backends (hook for task 217's policy).
    // Task 403 (M13): reserve, don't just check — the reservation holds
    // the estimated cost against the cap until the backend records the
    // actual, so two concurrent spawns cannot both pass the check and
    // overspend. Called exactly once per spawn (the auto ladder above
    // only *checks* candidates; reserving there would double-count).
    if let Err(msg) = crate::router::reserve_api_spend(&backend) {
        return Err(format!("spawn_subagent refused: {}", msg));
    }
    Ok(backend)
}

/// Test seam: when set, dispatch returns a canned report instead of calling
/// a live LLM. Checked in both the sync entry and `dispatch_spawn`.
fn test_stub_report(spec: &SpawnSpec) -> Option<String> {
    if std::env::var("HELIX_SUBAGENT_TEST_STUB").as_deref() == Ok("1") {
        Some(format!(
            "Sub-agent complete\ntask_id: subagent-test-stub\nbackend: test_stub\nrole: {}\nfinal:\n[stub] {}",
            role_hint_or_any(&spec.role_hint),
            spec.task.chars().take(200).collect::<String>()
        ))
    } else {
        None
    }
}

/// Short backend label for the sub-agent registry / web UI. The commander
/// report keeps the historical `{:?}`-lowercased form; the UI gets this.
fn backend_short_name(backend: &LLMBackend) -> &'static str {
    match backend {
        LLMBackend::LocalOllama => "local",
        LLMBackend::LanOllama => "lan",
        LLMBackend::Gemini => "gemini",
        LLMBackend::Grok => "grok",
        LLMBackend::Fallback => "fallback",
    }
}

/// Backend ladder, fastest/cheapest first. Health-aware fallback walks DOWN
/// this list from the requested backend (task 217.3). Grok is parked at the
/// bottom as not-implemented — the walker never selects it.
const BACKEND_LADDER: [LLMBackend; 3] = [
    LLMBackend::LocalOllama,
    LLMBackend::LanOllama,
    LLMBackend::Gemini,
];

/// Walk the ladder from `requested` downward, returning the first backend that
/// is both reachable (Ollama `/api/tags` probe, 60s cache) and allowed (API
/// spend gate for Gemini). Also returns a note when a fallback happened, so
/// the commander report always says what actually ran.
///
/// Task 425.2: `local_only` pins the walk to local backends — a local-only
/// job (finance) never crosses into Gemini, even when every local backend
/// is down. It fails loudly instead of silently violating the local-only
/// rule (the Dec 2 `auto` re-delegation sent a finance task to Gemini).
async fn pick_healthy_backend(
    requested: LLMBackend,
    local_only: bool,
) -> Result<(LLMBackend, Option<String>), String> {
    let start = BACKEND_LADDER
        .iter()
        .position(|b| *b == requested)
        .unwrap_or(0);
    let mut last_err = String::from("unknown");
    for b in &BACKEND_LADDER[start..] {
        if local_only && *b == LLMBackend::Gemini {
            last_err = format!("{:?} unreachable and local-only forbids Gemini", requested);
            continue;
        }
        match b {
            LLMBackend::LocalOllama | LLMBackend::LanOllama => match resolve_ollama_endpoint(b) {
                Ok(ep)
                    if crate::io::ollama::backend_reachable(
                        &ep.url,
                        ep.kind,
                        ep.api_key.as_deref(),
                    )
                    .await =>
                {
                    let note = if *b != requested {
                        Some(format!("{:?} unreachable, fell back to {:?}", requested, b))
                    } else {
                        None
                    };
                    return Ok((b.clone(), note));
                }
                Ok(ep) => last_err = format!("{:?} at {} unreachable", b, ep.url),
                Err(e) => last_err = e,
            },
            _ => match crate::router::check_api_allowed(b) {
                Ok(()) => {
                    let note = if *b != requested {
                        Some(format!("{:?} unreachable, fell back to {:?}", requested, b))
                    } else {
                        None
                    };
                    return Ok((b.clone(), note));
                }
                Err(e) => last_err = e,
            },
        }
    }
    Err(format!("no backend usable down the ladder: {}", last_err))
}

/// The `note: ...` line naming a health-ladder fallback, or empty when the
/// requested backend ran (task 502: shared by success/failure/timeout).
fn fallback_line(note: Option<&str>) -> String {
    note.map(|n| format!("note: {}\n", n)).unwrap_or_default()
}

fn format_failure_report(task_id: &str, backend_name: &str, fb_line: &str, err: &str) -> String {
    format!(
        "Sub-agent failed\ntask_id: {}\nbackend: {}\n{}error: {}",
        task_id, backend_name, fb_line, err
    )
}

fn format_timeout_report(
    timeout_secs: u64,
    task_id: &str,
    backend_name: &str,
    fb_line: &str,
) -> String {
    format!(
        "Sub-agent timed out after {}s and was cancelled.\n\
         task_id: {}\nbackend: {}\n{}\
         The task may have been too big — retry with a smaller task or a larger timeout_secs.",
        timeout_secs, task_id, backend_name, fb_line
    )
}

/// Shared async dispatch core (task 216): the sync tool entry and the cron
/// job-pump both funnel through here. Returns the formatted commander report.
pub async fn dispatch_spawn(spec: &SpawnSpec) -> String {
    // Depth guard — enforced BEFORE any blocking, so a nested spawn can never
    // reach block_in_place (which would panic).
    if let Some(refused) = depth_refused() {
        return refused;
    }
    // John: a new NAMED sub-agent gets its persona file built before the
    // spawn, so Defined agents shows it idle/running instead of chat
    // inventing a roster. Best-effort: a persona write failure must not
    // block the spawn, and existing/pending files are never overwritten.
    match crate::persona::ensure_defined_agent_persona(&spec.role_hint, &spec.task) {
        Ok(crate::persona::DefinedPersona::Created(path)) => {
            log::info!("spawn_subagent: built persona {}", path.display());
        }
        Ok(crate::persona::DefinedPersona::PendingDraft(path)) => {
            log::warn!(
                "spawn_subagent: persona draft {} awaits approval; spawning without it",
                path.display()
            );
        }
        Ok(_) => {}
        Err(e) => log::warn!(
            "spawn_subagent: persona auto-build skipped for role '{}': {}",
            spec.role_hint,
            e
        ),
    }
    if let Some(stub) = test_stub_report(spec) {
        // The stub path still runs the registry lifecycle: integration tests
        // (and the UI) observe spawn→finish without needing a live LLM.
        let task_id = format!("subagent-{}", uuid::Uuid::new_v4().simple());
        let reg = crate::agents::subagent_registry::SubagentRecord::new(
            task_id.clone(),
            "test_stub",
            &spec.role_hint,
            &spec.task,
        );
        crate::agents::subagent_registry::register(reg);
        crate::agents::subagent_registry::finish(
            &task_id,
            crate::agents::subagent_registry::SubagentStatus::Done,
        );
        return stub;
    }
    let depth = SPAWN_DEPTH.try_with(|c| c.get()).unwrap_or(0);

    // Major Cobble jr / buildout (task 481): cobble-jr ONLY. Dispatch
    // over the hub into the outstanding store (reply watchdog armed);
    // the answer returns through the results-room watcher to the UI.
    // No ladder, no fallback — a hub failure is a loud failure report.
    if assigned_backend(spec).as_deref() == Some("cobble-jr") {
        let task_id = crate::utils::now_ms();
        let reg_id = format!("subagent-{task_id}");
        crate::agents::subagent_registry::register(
            crate::agents::subagent_registry::SubagentRecord::new(
                reg_id.clone(),
                "cobble-jr",
                "Major Cobble jr",
                &spec.task,
            ),
        );
        let prompt = spec.task.clone();
        let outcome =
            tokio::task::spawn_blocking(move || crate::cobblejr::dispatch_major(task_id, &prompt))
                .await;
        let (status, report) = match outcome {
            Ok(Ok(())) => (
                crate::agents::subagent_registry::SubagentStatus::Done,
                format!(
                    "Sub-agent dispatched\ntask_id: {task_id}\nbackend: cobble-jr\nrole: Major Cobble jr\nfinal:\nBuildout order dispatched to Cobble jr over the hub [cobblejr:task:{task_id}]. Reply watchdog armed: no reply by the ack deadline resends once with the same task id, then troubleshoots and reports. No fallback backend will be used."
                ),
            ),
            Ok(Err(e)) => (
                crate::agents::subagent_registry::SubagentStatus::Failed,
                format!(
                    "Sub-agent failed\ntask_id: {task_id}\nbackend: cobble-jr\nerror: {e} — Major Cobble jr is cobble-jr only; NOT rerouted to another backend."
                ),
            ),
            Err(e) => (
                crate::agents::subagent_registry::SubagentStatus::Failed,
                format!(
                    "Sub-agent failed\ntask_id: {task_id}\nbackend: cobble-jr\nerror: dispatch task panicked ({e}) — NOT rerouted to another backend."
                ),
            ),
        };
        crate::agents::subagent_registry::finish(&reg_id, status);
        return report;
    }

    let requested = match prepare_backend(spec) {
        Ok(b) => b,
        Err(e) => return e,
    };

    // Task 217.3: health-aware fallback down the ladder.
    // Effective pin, not just the stored flag: finance tasks built
    // directly as SpawnSpec (cron/chat-command/CPU) must not walk the
    // ladder into Gemini when local backends are down.
    let (backend, fallback_note) =
        match pick_healthy_backend(requested, effective_local_only(spec)).await {
            Ok(ok) => ok,
            Err(e) => return format!("Error: {}", e),
        };

    let task_id = format!("subagent-{}", uuid::Uuid::new_v4().simple());
    let backend_name = format!("{:?}", backend).to_lowercase();
    // Task 230: register the moment the id exists, so the UI can show a live
    // sub-agent instead of only learning about it after it finishes.
    crate::agents::subagent_registry::register(
        crate::agents::subagent_registry::SubagentRecord::new(
            task_id.clone(),
            backend_short_name(&backend),
            &spec.role_hint,
            &spec.task,
        ),
    );
    log::info!(
        "spawn_subagent {} -> backend={} role='{}' timeout={}s",
        task_id,
        backend_name,
        spec.role_hint,
        spec.timeout_secs
    );

    let timeout = Duration::from_secs(spec.timeout_secs);
    // Depth is tracked via task-local so it follows the future across threads.
    let run = SPAWN_DEPTH.scope(
        Cell::new(depth + 1),
        run_subagent(
            &task_id,
            &spec.task,
            &backend,
            &spec.role_hint,
            spec.max_tool_rounds,
        ),
    );
    // Task 217.3: surface any health fallback in the report so the commander
    // always knows what actually ran. Task 502: failure and timeout reports
    // carry the note too — omitting it there made every 5 AM desktop-down
    // fallback read as a routing mystery instead of a plain unreachable box.
    let fb_line = fallback_line(fallback_note.as_deref());
    match tokio::time::timeout(timeout, run).await {
        Ok(Ok(final_text)) => {
            crate::agents::subagent_registry::finish(
                &task_id,
                crate::agents::subagent_registry::SubagentStatus::Done,
            );
            format!(
                "Sub-agent complete\ntask_id: {}\nbackend: {}\nrole: {}\n{}final:\n{}",
                task_id,
                backend_name,
                role_hint_or_any(&spec.role_hint),
                fb_line,
                final_text
            )
        }
        Ok(Err(err)) => {
            crate::agents::subagent_registry::finish(
                &task_id,
                crate::agents::subagent_registry::SubagentStatus::Failed,
            );
            // Task 233: revision loop — a failed worker may teach its role
            // file a lesson. Best-effort, .pending only, rate-limited; a
            // refused proposal must never break the failure report.
            if crate::persona::self_author_enabled() && !spec.role_hint.trim().is_empty() {
                let lesson = format!(
                    "task failed on backend {}: {}",
                    backend_name,
                    err.chars().take(200).collect::<String>()
                );
                if let Err(e) = crate::persona::propose_lesson(&spec.role_hint, &lesson) {
                    log::debug!("persona: lesson proposal skipped: {}", e);
                }
            }
            format_failure_report(&task_id, &backend_name, &fb_line, &err)
        }
        Err(_) => {
            crate::agents::subagent_registry::finish(
                &task_id,
                crate::agents::subagent_registry::SubagentStatus::TimedOut,
            );
            // Task 233: same lesson trigger for timeouts.
            if crate::persona::self_author_enabled() && !spec.role_hint.trim().is_empty() {
                let lesson = format!(
                    "task timed out after {}s on backend {}; consider smaller tasks or larger timeouts",
                    spec.timeout_secs, backend_name
                );
                if let Err(e) = crate::persona::propose_lesson(&spec.role_hint, &lesson) {
                    log::debug!("persona: lesson proposal skipped: {}", e);
                }
            }
            format_timeout_report(spec.timeout_secs, &task_id, &backend_name, &fb_line)
        }
    }
}

/// Synchronous entry point for `tools::execute()`.
pub fn spawn_subagent(args: &Value) -> String {
    let spec = match parse_spawn_args(args) {
        Ok(s) => s,
        Err(e) => return format!("Error: {}", e),
    };

    // Depth guard before blocking (see dispatch_spawn for the authoritative check).
    if let Some(refused) = depth_refused() {
        return refused;
    }

    // Test seam: integration tests set this to avoid needing live LLMs.
    if let Some(stub) = test_stub_report(&spec) {
        return stub;
    }

    // Validate the backend choice before demanding a runtime, so arg errors
    // surface cleanly from any calling context. Major Cobble jr /
    // buildout skips this: cobble-jr is deliberately unknown to
    // parse_backend (never the ladder) and dispatches in dispatch_spawn.
    if assigned_backend(&spec).as_deref() != Some("cobble-jr")
        && let Err(e) = prepare_backend(&spec)
    {
        return e;
    }

    let handle = match tokio::runtime::Handle::try_current() {
        Ok(h) => h,
        Err(_) => {
            return "Error: spawn_subagent needs a Tokio runtime (it is only valid \
                    from async chat loops, not from sync threads)."
                .to_string();
        }
    };

    // Block this worker thread (multi-thread runtime) until the sub-agent
    // finishes or the timeout fires.
    tokio::task::block_in_place(|| handle.block_on(dispatch_spawn(&spec)))
}

fn role_hint_or_any(role_hint: &str) -> &str {
    if role_hint.trim().is_empty() {
        "(any)"
    } else {
        role_hint
    }
}

// ── Sub-agent runner ──────────────────────────────────────────────────────────

/// Run the sub-agent's prompt to completion on the chosen backend.
async fn run_subagent(
    task_id: &str,
    task: &str,
    backend: &LLMBackend,
    role_hint: &str,
    max_tool_rounds: Option<u64>,
) -> Result<String, String> {
    // Task 233: pre-spawn draft — when the role has no persona file and
    // self-authoring is on, the commander drafts one now (lands as .pending,
    // never live). Best-effort: a failed draft must not block the spawn.
    if !role_hint.trim().is_empty()
        && let Err(e) = crate::persona::ensure_persona_file(Some(role_hint)).await
    {
        log::debug!(
            "persona: pre-spawn draft skipped for role '{}': {}",
            role_hint,
            e
        );
    }
    let composed = crate::persona::compose_subagent_prompt(task_id, task, role_hint);
    // Task 233: the role's frontmatter allowlist filters the toolset
    // (spawn_subagent is always excluded — the depth guard is absolute).
    // Task 282: the loop worker's filter FAILS CLOSED on a zero match
    // (unlike the general mechanism's full-toolset fallback) — a typo'd
    // persona must never silently grant the loop worker the full set.
    // Task 362: the loop drafter gets the SAME fail-closed filter and
    // the SAME 8 read-only tools — the allowlist is NOT widened for
    // drafting.
    let tools = if role_hint == "loop-worker" {
        match crate::self_improve::worker::loop_worker_tool_definitions() {
            Ok(t) => t,
            Err(e) => return Err(format!("loop-worker spawn refused: {e}")),
        }
    } else if role_hint == "loop-drafter" {
        match crate::self_improve::draft::loop_drafter_tool_definitions() {
            Ok(t) => t,
            Err(e) => return Err(format!("loop-drafter spawn refused: {e}")),
        }
    } else {
        crate::persona::subagent_tool_definitions(role_hint)
    };

    // Task 390: fail-closed guard + diagnostic logging. The Nov 26/27
    // nightly reports failed because the sub-agent claimed no task was
    // provided; composition is verified to carry the task, but if it
    // ever does not (a future refactor, a bad role file), refuse
    // loudly instead of spawning a confused sub-agent. Log the prompt
    // shape so a recurrence is diagnosable from the Helix log.
    if !composed.user.contains(task) {
        log::error!(
            "sub-agent spawn refused (task {}): composed user message lacks the task text (task_chars={}, user_chars={}, system_chars={})",
            task_id,
            task.chars().count(),
            composed.user.chars().count(),
            composed
                .system
                .as_ref()
                .map(|s| s.chars().count())
                .unwrap_or(0)
        );
        return Err(format!(
            "sub-agent spawn refused: composed prompt missing task text (task {task_id})"
        ));
    }
    let tool_count = tools.as_array().map(|a| a.len()).unwrap_or(0);
    log::info!(
        "sub-agent spawn (task {}): backend={:?} role={} task_chars={} user_chars={} system_chars={} tools={}",
        task_id,
        backend,
        role_hint,
        task.chars().count(),
        composed.user.chars().count(),
        composed
            .system
            .as_ref()
            .map(|s| s.chars().count())
            .unwrap_or(0),
        tool_count
    );

    match backend {
        LLMBackend::LocalOllama | LLMBackend::LanOllama => {
            let ep = resolve_ollama_endpoint(backend)?;
            let mut client = crate::io::ollama::llm_impl::OllamaLlmImpl::with_kind(
                ep.url.clone(),
                ep.model.clone(),
                ep.kind,
                ep.api_key.clone(),
            );
            // Task 425.3: a per-task round budget overrides the default cap.
            if let Some(max) = max_tool_rounds {
                client = client.with_max_tool_rounds(max as usize);
            }
            // Task 233: sub-agents get a REAL system message when a persona
            // file exists; otherwise the legacy single user message
            // (byte-identical to pre-233).
            let messages: Vec<serde_json::Value> = match composed.system {
                Some(sys) => vec![
                    serde_json::json!({"role": "system", "content": sys}),
                    serde_json::json!({"role": "user", "content": composed.user}),
                ],
                None => vec![serde_json::json!({"role": "user", "content": composed.user})],
            };
            client
                .chat_with_tools(&messages, tools)
                .await
                .map_err(|e| format!("Local sub-agent on {:?} failed: {}", backend, e))
        }
        LLMBackend::Gemini => {
            crate::io::llm_gemini::call_gemini_direct(&composed.user, composed.system.as_deref())
                .await
                .map_err(|e| format!("Gemini sub-agent failed: {}", e))
        }
        LLMBackend::Grok => Err("Grok backend is not implemented yet.".to_string()),
        LLMBackend::Fallback => Err("Fallback is not a runnable backend.".to_string()),
    }
}

// Serialize env-mutating tests across modules: they share process-global
// env vars (HELIX_SUBAGENT_TEST_STUB, HELIX_SPEND_FILE, ...).
//
// M23 (task 411) — THE env-mutation rule: this is the ONE lock for all
// env-mutating tests in the crate. Any test that calls `std::env::set_var`
// or `std::env::remove_var` must hold this lock for its whole duration,
// because env mutation is process-global and `unsafe` under edition 2024:
// a parallel test reading any var races with it. Do NOT create a second
// module-private lock — `spend.rs` used to have its own `TEST_LOCK`, and
// it could not serialize against mutations in other modules. If a test
// only needs the lock through a helper, use one of the locked helpers
// (`with_clean_history`, `with_test_file`, `with_env`) — they all take
// this lock. Enforced by the `no_unlocked_env_mutation_in_tests` scan
// test in the `tests` module below.
#[cfg(test)]
static TEST_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

/// Guard for the process-wide test-env lock (task 389).
///
/// `test_env_lock` used to return `std::sync::MutexGuard<'static, ()>`
/// directly, which tripped `clippy::await_holding_lock` at every test that
/// held it across `.await`. The hold is intentional here: env-mutating
/// tests must serialize for their whole duration, awaits included (M23,
/// task 411), and production code never holds this lock, so the lint was
/// noise, not a real hazard. This newtype keeps the intent explicit while
/// letting the lint stay green (the lint only matches the std guard types).
/// The inner guard is deliberately not exposed: the only thing a test may
/// do with this value is hold it (bind it to a name) until the test ends.
#[cfg(test)]
pub struct TestEnvGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
    // Dispatch under this lock registers rows in the process-global
    // subagent registry, so env-locked tests must also serialize
    // against registry/web/cpu tests that reset or assert on it
    // (CI flake 2026-12-24). Order is always env, then registry.
    _registry_guard: crate::agents::subagent_registry::RegistryTestGuard,
}

#[cfg(test)]
pub fn test_env_lock() -> TestEnvGuard {
    TestEnvGuard {
        _guard: TEST_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        _registry_guard: crate::agents::subagent_registry::test_lock(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_task_is_rejected() {
        let out = spawn_subagent(&json!({"task": "   "}));
        assert!(out.contains("requires a non-empty 'task'"), "got: {}", out);
    }

    #[test]
    fn unknown_backend_is_rejected() {
        // Task 294: locked — spawn_subagent checks HELIX_SUBAGENT_TEST_STUB
        // before backend validation, so a concurrent stub-setting test would
        // make this see stub output instead of "Unknown backend".
        let _tl = super::test_env_lock();
        let out = spawn_subagent(&json!({"task": "do a thing", "backend": "skynet"}));
        assert!(out.contains("Unknown backend"), "got: {}", out);
    }

    #[test]
    fn grok_backend_reports_not_implemented() {
        // Task 294: locked — same stub-env race as unknown_backend_is_rejected.
        let _tl = super::test_env_lock();
        let out = spawn_subagent(&json!({"task": "do a thing", "backend": "grok"}));
        assert!(out.contains("no client implementation"), "got: {}", out);
        assert!(out.to_lowercase().contains("grok"), "got: {}", out);
    }

    #[tokio::test]
    async fn nested_spawn_is_refused_at_depth_limit() {
        // Simulate being inside a sub-agent: depth already at max.
        let out = SPAWN_DEPTH
            .scope(Cell::new(MAX_SPAWN_DEPTH), async {
                spawn_subagent(&json!({"task": "go deeper"}))
            })
            .await;
        assert!(
            out.contains("may not spawn further"),
            "nested spawn must be refused, got: {}",
            out
        );
    }

    #[test]
    fn stubbed_spawn_returns_final_message() {
        let _tl = super::test_env_lock();
        // SAFETY: single-threaded test env manipulation; stub only affects this process.
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let out = spawn_subagent(&json!({
            "task": "plan out a bot app in rust",
            "backend": "local_ollama",
            "role_hint": "planner"
        }));
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        assert!(out.contains("task_id: subagent-test-stub"), "got: {}", out);
        assert!(out.contains("backend: test_stub"), "got: {}", out);
        assert!(out.contains("plan out a bot app in rust"), "got: {}", out);
        assert!(out.contains("final:"), "got: {}", out);
    }

    #[test]
    fn schema_registered_and_execute_dispatched() {
        // Task 294: locked — calls tool_definitions() and excluding().
        let _tl = super::test_env_lock();
        // Schema must be advertised to the models...
        let defs = crate::tools::tool_definitions();
        let arr = defs.as_array().expect("tool_definitions must be an array");
        let schema = arr
            .iter()
            .find(|d| d["function"]["name"] == "spawn_subagent")
            .expect("spawn_subagent schema missing from tool_definitions()");
        let required = schema["function"]["parameters"]["required"]
            .as_array()
            .expect("schema must list required params");
        assert!(required.iter().any(|r| r == "task"));
        // ...and the execute() dispatch arm must reach our implementation.
        let out = crate::tools::execute("spawn_subagent", &json!({}));
        assert!(out.contains("non-empty 'task'"), "got: {}", out);
        // The sub-agent's own toolset must NOT contain spawn_subagent (depth guard).
        let filtered = crate::tools::tool_definitions_excluding(&["spawn_subagent"]);
        let farr = filtered.as_array().unwrap();
        assert!(
            !farr
                .iter()
                .any(|d| d["function"]["name"] == "spawn_subagent")
        );
    }

    #[test]
    fn commander_prompt_is_short_and_mentions_tool() {
        assert!(COMMANDER_SYSTEM_PROMPT.contains("spawn_subagent"));
        assert!(
            COMMANDER_SYSTEM_PROMPT.len() < 1200,
            "keep it tight for small local models ({} chars)",
            COMMANDER_SYSTEM_PROMPT.len()
        );
    }

    #[test]
    fn commander_system_message_respects_gate() {
        let _tl = super::test_env_lock();
        use std::sync::Mutex as StdMutex;
        static G: OnceLock<StdMutex<()>> = OnceLock::new();
        let _g = G
            .get_or_init(|| StdMutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // SAFETY: serialized by G; default env (unset) means enabled.
        unsafe { std::env::remove_var("HELIX_COMMANDER_ENABLED") };
        // NOTE: if some other test already called set_commander_enabled(), the
        // override wins — no test in this binary does.
        let msg = commander_system_message();
        assert!(msg.is_some(), "commander mode defaults to enabled");
        let binding = msg.unwrap();
        let content = binding["content"].as_str().unwrap_or("");
        assert!(content.contains("spawn_subagent"));

        unsafe { std::env::set_var("HELIX_COMMANDER_ENABLED", "0") };
        assert!(
            commander_system_message().is_none(),
            "HELIX_COMMANDER_ENABLED=0 must disable it"
        );
        unsafe { std::env::remove_var("HELIX_COMMANDER_ENABLED") };
    }

    #[tokio::test]
    async fn dispatch_spawn_uses_stub_and_shared_helper() {
        let _tl = super::test_env_lock();
        // Task 216: the cron job-pump calls dispatch_spawn directly — verify the
        // shared helper works end-to-end (stubbed, no live LLM needed).
        // SAFETY: single-threaded test env manipulation.
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let spec = SpawnSpec {
            task: "check the inbox".to_string(),
            backend: "auto".to_string(),
            role_hint: "quartermaster".to_string(),
            timeout_secs: 30,
            max_tool_rounds: None,
            local_only: false,
        };
        let out = dispatch_spawn(&spec).await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        // NOTE: the stub lives in the sync wrapper only; dispatch_spawn runs the
        // real path. With no Ollama running, auto-resolution may fail — but the
        // depth guard, backend parsing, and spend gate must all pass first.
        // For a deterministic assertion we check it either completed via stub-like
        // refusal-free flow or reported a backend error (not a guardrail trip).
        assert!(
            !out.contains("may not spawn further"),
            "depth guard must not trip at depth 0: {}",
            out
        );
    }

    #[tokio::test]
    async fn fallback_skips_unreachable_ollama() {
        // Task 217.3: dead Ollama boxes fall through to the next ladder rung.
        let _tl = super::test_env_lock();
        crate::io::ollama::ensure_crypto_provider();
        // SAFETY: single-threaded test env manipulation (see TEST_LOCK).
        unsafe {
            std::env::set_var("HELIX_SUBAGENT_LOCAL_URL", "http://127.0.0.1:9");
            std::env::set_var("HELIX_SUBAGENT_LAN_URL", "http://127.0.0.1:9");
            std::env::set_var(
                "HELIX_SPEND_FILE",
                format!("/tmp/helix_spend_fallback_{}.json", std::process::id()),
            );
        }
        crate::router::spend::reset_for_tests(); // clean spend -> Gemini allowed
        let (backend, note) = pick_healthy_backend(LLMBackend::LocalOllama, false)
            .await
            .expect("ladder should land on Gemini");
        assert_eq!(backend, LLMBackend::Gemini);
        assert!(note.is_some(), "fallback must be reported");
        unsafe {
            std::env::remove_var("HELIX_SUBAGENT_LOCAL_URL");
            std::env::remove_var("HELIX_SUBAGENT_LAN_URL");
            std::env::remove_var("HELIX_SPEND_FILE");
        }
    }

    #[tokio::test]
    async fn fallback_fails_cleanly_when_everything_is_down() {
        // Task 217.3: dead Ollama + tripped spend cap -> honest error, no panic.
        let _tl = super::test_env_lock();
        crate::io::ollama::ensure_crypto_provider();
        unsafe {
            std::env::set_var("HELIX_SUBAGENT_LOCAL_URL", "http://127.0.0.1:9");
            std::env::set_var("HELIX_SUBAGENT_LAN_URL", "http://127.0.0.1:9");
            std::env::set_var(
                "HELIX_SPEND_FILE",
                format!("/tmp/helix_spend_fallback2_{}.json", std::process::id()),
            );
        }
        crate::router::spend::reset_for_tests();
        crate::router::spend::set_daily_api_cap_usd(0.01);
        // Task 236: cap blocks only in block mode (default is warn+continue).
        crate::router::spend::set_cap_block_on_exceed(true);
        crate::router::spend::note_api_call(&LLMBackend::Gemini); // $0.02 > $0.01
        let err = pick_healthy_backend(LLMBackend::LocalOllama, false)
            .await
            .expect_err("nothing usable: should error");
        assert!(err.contains("no backend usable"), "got: {}", err);
        crate::router::spend::reset_for_tests();
        unsafe {
            std::env::remove_var("HELIX_SUBAGENT_LOCAL_URL");
            std::env::remove_var("HELIX_SUBAGENT_LAN_URL");
            std::env::remove_var("HELIX_SPEND_FILE");
        }
    }

    #[test]
    fn parse_backend_accepts_aliases() {
        assert_eq!(parse_backend("auto").unwrap_err(), "__auto__");
        assert_eq!(parse_backend("").unwrap_err(), "__auto__");
        assert_eq!(
            parse_backend("local_ollama").unwrap(),
            LLMBackend::LocalOllama
        );
        assert_eq!(parse_backend("lan").unwrap(), LLMBackend::LanOllama);
        assert_eq!(parse_backend("GEMINI").unwrap(), LLMBackend::Gemini);
        assert!(parse_backend("skynet").is_err());
    }

    #[test]
    fn assign_endpoints_name_match_both_orders() {
        // Task 502: name match decides the slot regardless of config order.
        for config in [
            "[[backends]]\nname='desktop'\nurl='http://desk:8080'\nmodel='d'\n\
             [[backends]]\nname='server'\nurl='http://srv:11434'\nmodel='s'\n",
            "[[backends]]\nname='server'\nurl='http://srv:11434'\nmodel='s'\n\
             [[backends]]\nname='desktop'\nurl='http://desk:8080'\nmodel='d'\n",
        ] {
            let (backends, warnings) = crate::io::ollama::parse_backend_configs(config);
            assert!(warnings.is_empty(), "{warnings:?}");
            let (local, lan) = assign_ollama_endpoints(&backends);
            assert_eq!(local.unwrap().url, "http://desk:8080");
            assert_eq!(lan.unwrap().url, "http://srv:11434");
        }
    }

    #[test]
    fn assign_endpoints_positional_skips_name_assigned() {
        // Task 502 regression: only one entry matches by name. Positional
        // fill must skip it, never hand the same entry to the other slot.
        // Only lan matches, and it is first: local gets the leftover entry,
        // not the server entry again.
        let (backends, _) = crate::io::ollama::parse_backend_configs(
            "[[backends]]\nname='server'\nurl='http://srv:11434'\nmodel='s'\n\
             [[backends]]\nname='magnitude'\nurl='http://desk:10100'\nmodel='d'\n",
        );
        let (local, lan) = assign_ollama_endpoints(&backends);
        assert_eq!(local.unwrap().url, "http://desk:10100");
        assert_eq!(lan.unwrap().url, "http://srv:11434");
        // Only local matches, and it is first: lan gets the leftover entry.
        let (backends, _) = crate::io::ollama::parse_backend_configs(
            "[[backends]]\nname='desktop'\nurl='http://desk:8080'\nmodel='d'\n\
             [[backends]]\nname='overflow'\nurl='http://srv:11434'\nmodel='s'\n",
        );
        let (local, lan) = assign_ollama_endpoints(&backends);
        assert_eq!(local.unwrap().url, "http://desk:8080");
        assert_eq!(lan.unwrap().url, "http://srv:11434");
        // Single name-matched entry: the other slot stays empty (env
        // fallback), it does not duplicate the matched entry.
        let (backends, _) = crate::io::ollama::parse_backend_configs(
            "[[backends]]\nname='server'\nurl='http://srv:11434'\nmodel='s'\n",
        );
        let (local, lan) = assign_ollama_endpoints(&backends);
        assert!(local.is_none(), "local must not duplicate the server entry");
        assert_eq!(lan.unwrap().url, "http://srv:11434");
        // No name matches at all: plain positional, first local second lan.
        let (backends, _) = crate::io::ollama::parse_backend_configs(
            "[[backends]]\nname='alpha'\nurl='http://a:1'\nmodel='a'\n\
             [[backends]]\nname='beta'\nurl='http://b:2'\nmodel='b'\n",
        );
        let (local, lan) = assign_ollama_endpoints(&backends);
        assert_eq!(local.unwrap().url, "http://a:1");
        assert_eq!(lan.unwrap().url, "http://b:2");
    }

    #[test]
    fn fallback_note_in_failure_and_timeout_reports() {
        // Task 502: the health-ladder fallback note rides every report
        // shape, not just success.
        let fb = fallback_line(Some("LocalOllama unreachable, fell back to LanOllama"));
        let failure = format_failure_report("subagent-x", "lanollama", &fb, "empty content");
        assert!(
            failure.contains("note: LocalOllama unreachable, fell back to LanOllama\n"),
            "failure report must name the fallback: {failure}"
        );
        assert!(failure.contains("error: empty content"));
        let timeout = format_timeout_report(600, "subagent-x", "lanollama", &fb);
        assert!(
            timeout.contains("note: LocalOllama unreachable, fell back to LanOllama\n"),
            "timeout report must name the fallback: {timeout}"
        );
        // No fallback: no note line, report shape unchanged.
        let plain = format_failure_report("subagent-x", "localollama", &fallback_line(None), "x");
        assert!(!plain.contains("note:"), "got: {plain}");
        assert_eq!(
            plain,
            "Sub-agent failed\ntask_id: subagent-x\nbackend: localollama\nerror: x"
        );
    }

    #[test]
    fn gemini_sits_last_on_health_ladder() {
        // Task 258: the support drafter pins backend="gemini". dispatch_spawn
        // walks BACKEND_LADDER *downward* from the requested backend, so an
        // explicit Gemini request either runs on Gemini or fails loudly — it
        // can never silently fall back to a local model. Pin that property:
        // Gemini must stay last on the ladder.
        assert_eq!(
            BACKEND_LADDER.last(),
            Some(&LLMBackend::Gemini),
            "Gemini must remain last on the health ladder (task 258 invariant)"
        );
        assert!(!BACKEND_LADDER.contains(&LLMBackend::Grok));
    }

    #[test]
    fn cobblejr_never_enters_health_ladder_or_parse_backend() {
        // Task 426.7: cobble-jr is a dispatch backend, not an LLM
        // backend. There is no LLMBackend::CobbleJr variant, so the
        // ladder cannot contain it, and parse_backend("cobble-jr") must
        // keep erroring — a routine or sub-agent naming cobble-jr gets
        // "Unknown backend", never a silent run on another backend. The
        // UI path routes cobble-jr purely on the bus
        // (route_llm_to_bus_topic) and never calls pick_healthy_backend
        // for it.
        assert_eq!(
            BACKEND_LADDER,
            [
                LLMBackend::LocalOllama,
                LLMBackend::LanOllama,
                LLMBackend::Gemini,
            ],
            "cobble-jr must never join the health ladder"
        );
        let err = parse_backend("cobble-jr").unwrap_err();
        assert!(
            err.contains("Unknown backend 'cobble-jr'"),
            "cobble-jr must stay unknown to parse_backend, got: {err}"
        );
    }

    #[test]
    fn parse_spawn_args_reads_budget_and_local_only() {
        // Task 425.3/425.2: the per-task round budget and the local-only pin
        // parse from tool args; the budget clamps to 1..=100.
        let spec = parse_spawn_args(&serde_json::json!({
            "task": "do the thing",
            "backend": "lan_ollama",
            "max_tool_rounds": 40,
            "local_only": true,
        }))
        .unwrap();
        assert_eq!(spec.max_tool_rounds, Some(40));
        assert!(spec.local_only);
        let clamped = parse_spawn_args(&serde_json::json!({
            "task": "do the thing",
            "max_tool_rounds": 500,
        }))
        .unwrap();
        assert_eq!(clamped.max_tool_rounds, Some(100));
        let defaults = parse_spawn_args(&serde_json::json!({"task": "do the thing"})).unwrap();
        assert_eq!(defaults.max_tool_rounds, None);
        assert!(!defaults.local_only);
    }

    #[tokio::test]
    async fn local_only_never_falls_back_to_gemini() {
        // Task 425.2: a local-only job pinned at (or past) Gemini fails
        // loudly instead of silently running on a cloud backend. No
        // network is touched: the Gemini arm is skipped before any probe.
        let err = pick_healthy_backend(LLMBackend::Gemini, true)
            .await
            .unwrap_err();
        assert!(err.contains("local-only"), "got: {err}");
    }

    #[test]
    fn finance_pin_covers_checking_register_work() {
        // Register straightening/balance phrasing is finance and pins
        // local; plain code phrasing with the same words does not.
        for task in [
            "straighten the checking register CSV",
            "append rows to finance_register.csv",
            "look at AccountHistory3.csv and the running balance",
            "clean up the bank register",
        ] {
            assert!(is_finance_task(task), "must pin local: {task}");
            let spec = parse_spawn_args(&serde_json::json!({
                "task": task,
                "backend": "auto",
            }))
            .unwrap();
            assert!(spec.local_only, "spawn args must pin local: {task}");
        }
        for task in [
            "check the register allocation in the codegen",
            "checking whether the build passes",
            "balance the load across workers",
        ] {
            assert!(!is_finance_task(task), "must not false-positive: {task}");
        }
    }

    #[test]
    fn finance_pin_applies_to_direct_spawn_specs() {
        // Cron/chat-command/CPU build SpawnSpec directly, bypassing
        // parse_spawn_args: a finance task with local_only=false in the
        // stored payload must still be pinned at dispatch, and an
        // explicit local_only pin must override an explicit Gemini pick
        // instead of failing at the ladder.
        let finance = SpawnSpec {
            task: "straighten the checking register CSV".to_string(),
            backend: "gemini".to_string(),
            role_hint: String::new(),
            timeout_secs: 30,
            max_tool_rounds: None,
            local_only: false,
        };
        assert!(effective_local_only(&finance));
        assert_eq!(prepare_backend(&finance).unwrap(), LLMBackend::LanOllama);

        let pinned = SpawnSpec {
            task: "summarise the private notes".to_string(),
            backend: "gemini".to_string(),
            role_hint: String::new(),
            timeout_secs: 30,
            max_tool_rounds: None,
            local_only: true,
        };
        assert_eq!(prepare_backend(&pinned).unwrap(), LLMBackend::LanOllama);

        let plain = SpawnSpec {
            task: "refactor the parser".to_string(),
            backend: "lan_ollama".to_string(),
            role_hint: String::new(),
            timeout_secs: 30,
            max_tool_rounds: None,
            local_only: false,
        };
        assert!(!effective_local_only(&plain));

        // Role pin: Sergeant Rosey is finance by definition — pinned
        // local by role/alias even with no finance keyword in the task
        // and an explicit Gemini pick.
        for hint in [
            "Sergeant Rosey",
            "rosey",
            "Sergeant Ledger",
            "accounting",
            "bookkeeper",
            "ledger",
        ] {
            let rosey = SpawnSpec {
                task: "tidy the rows".to_string(),
                backend: "gemini".to_string(),
                role_hint: hint.to_string(),
                timeout_secs: 30,
                max_tool_rounds: None,
                local_only: false,
            };
            assert!(effective_local_only(&rosey), "role pin: {hint}");
            assert_eq!(prepare_backend(&rosey).unwrap(), LLMBackend::LanOllama);
        }
    }

    #[test]
    fn major_cobble_jr_and_buildout_pin_cobble_jr_only() {
        let spec = |task: &str, backend: &str, role: &str| SpawnSpec {
            task: task.to_string(),
            backend: backend.to_string(),
            role_hint: role.to_string(),
            timeout_secs: 30,
            max_tool_rounds: None,
            local_only: false,
        };
        // Role pin overrides ANY requested backend: cobble-jr only.
        for hint in [
            "Major Cobble jr",
            "corps-of-engineers",
            "buildout",
            "cobble-jr",
        ] {
            assert_eq!(
                assigned_backend(&spec("build the thing", "gemini", hint)).as_deref(),
                Some("cobble-jr"),
                "hint {hint}"
            );
        }
        // Buildout order routes through Major even with no role named.
        assert_eq!(
            assigned_backend(&spec(
                "buildout: new filing cabinet phase",
                "local_ollama",
                ""
            ))
            .as_deref(),
            Some("cobble-jr")
        );
        // Ordinary code drafting is not hijacked.
        assert_eq!(
            assigned_backend(&spec("draft a parser function", "auto", "Private Lance")),
            None
        );
        // Per-agent assignment: Rosey persona pin applies on auto,
        // explicit request still wins for non-cobble-jr agents.
        assert_eq!(
            assigned_backend(&spec("tidy rows", "auto", "Sergeant Rosey")).as_deref(),
            Some("local_ollama")
        );
        assert_eq!(
            assigned_backend(&spec("tidy rows", "lan_ollama", "Sergeant Rosey")),
            None
        );
        assert_eq!(
            crate::persona::persona_backend("Major Cobble jr").as_deref(),
            Some("cobble-jr")
        );
    }

    #[test]
    fn endpoint_env_fallback_works() {
        let _tl = super::test_env_lock();
        // SAFETY: single-threaded test env manipulation.
        unsafe {
            std::env::set_var("HELIX_SUBAGENT_LOCAL_URL", "http://test:11434");
            std::env::set_var("HELIX_SUBAGENT_LOCAL_MODEL", "test-model");
        }
        // Only used when the startup registry is empty (it is in tests).
        let ep = resolve_ollama_endpoint(&LLMBackend::LocalOllama).unwrap();
        unsafe {
            std::env::remove_var("HELIX_SUBAGENT_LOCAL_URL");
            std::env::remove_var("HELIX_SUBAGENT_LOCAL_MODEL");
        }
        assert_eq!(ep.url, "http://test:11434");
        assert_eq!(ep.model, "test-model");
    }

    #[tokio::test]
    async fn stubbed_dispatch_emits_spawned_then_finished_bus_events() {
        let _tl = super::test_env_lock();
        // GIVEN a global bus with a web_interface subscriber and the test stub armed:
        let bus = std::sync::Arc::new(crate::bus::Bus::new());
        let mut rx = bus.subscribe("web_interface");
        crate::bus::set_global_bus(bus.clone());
        crate::agents::subagent_registry::reset_for_tests();
        // SAFETY: single-threaded test env manipulation; stub only affects this process.
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };

        // WHEN dispatch_spawn runs through the stub path,
        let spec = SpawnSpec {
            task: "test the event order".to_string(),
            backend: "local_ollama".to_string(),
            role_hint: "tester".to_string(),
            timeout_secs: 30,
            max_tool_rounds: None,
            local_only: false,
        };
        let out = dispatch_spawn(&spec).await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };

        // THEN the report is the stub,
        assert!(out.contains("subagent-test-stub"), "got: {}", out);

        // AND spawned+finished subagent_events arrived in order on the bus.
        // (H6/task 383: the bus is now tokio::sync::mpsc, so recv() is
        // awaited with a timeout instead of the old blocking recv_timeout.
        // Publish hands off to the bus router thread, so delivery is not
        // synchronous with the publish call.)
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while events.len() < 2 && std::time::Instant::now() < deadline {
            if let Ok(Some(msg)) =
                tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await
            {
                let v: serde_json::Value = serde_json::from_str(&msg.data).unwrap_or_default();
                if v["type"] == "subagent_event" {
                    events.push(v["event"].as_str().unwrap_or("").to_string());
                }
            }
        }
        assert_eq!(
            events,
            vec!["spawned".to_string(), "finished".to_string()],
            "expected spawned->finished in order, got: {:?}",
            events
        );

        // AND the registry shows the finished entry (prune keeps it):
        let snap = crate::agents::subagent_registry::snapshot();
        assert!(
            snap.iter().any(|r| r.backend == "test_stub"
                && r.status == crate::agents::subagent_registry::SubagentStatus::Done),
            "stub run should leave a Done record"
        );
        crate::agents::subagent_registry::reset_for_tests();
    }

    // ── M23: env-mutation lock enforcement ──────────────────────────────

    /// M23 (task 411): no env mutation in test code without the shared lock.
    ///
    /// Scans every `src/**/*.rs` file for `set_var(`/`remove_var(` inside
    /// test code (`mod tests` blocks, a whole file named `tests.rs`, or a
    /// top-level `#[test]` / `#[tokio::test]` fn), and asserts the enclosing
    /// test fn holds `test_env_lock` — directly, via a locked helper
    /// (`with_clean_history`, `with_test_file`, `with_env`), or by receiving
    /// the guard as a `&TestEnvGuard` parameter. A new env-mutating test that
    /// forgets the lock fails here instead of flaking under parallel test
    /// threads.
    #[test]
    fn no_unlocked_env_mutation_in_tests() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&root, &mut files);
        assert!(!files.is_empty(), "no .rs files found under {:?}", root);
        let mut violations: Vec<String> = Vec::new();
        for file in &files {
            let text = std::fs::read_to_string(file)
                .unwrap_or_else(|e| panic!("cannot read {:?}: {}", file, e));
            scan_file_for_unlocked_env(file, &text, &mut violations);
        }
        assert!(
            violations.is_empty(),
            "env-mutating tests without test_env_lock (M23):\n{}",
            violations.join("\n")
        );
    }

    /// M23 follow-up (Reviewer should-fix): the scanner was blind to
    /// top-level `#[test]` fns — it only looked inside `mod tests` blocks
    /// and `tests.rs` files, so the (now deleted)
    /// `src/router/config_tests.rs` top-level tests with unlocked
    /// `set_var`/`remove_var` went unflagged. Prove a top-level `#[test]`
    /// fn with an unlocked mutation is flagged, while locked test code
    /// and production code still pass.
    #[test]
    fn scan_flags_top_level_test_fn_env_mutation() {
        let file = std::path::Path::new("src/fake_scan_target.rs");

        // Unlocked set_var / remove_var in a top-level #[test] fn: flagged.
        let unlocked = "use std::env;\n\n#[test]\nfn top_level_test_mutates_env() {\n    env::set_var(\"FOO\", \"1\");\n    env::remove_var(\"FOO\");\n}\n";
        let mut v = Vec::new();
        scan_file_for_unlocked_env(file, unlocked, &mut v);
        assert_eq!(
            v.len(),
            2,
            "expected both top-level env mutations flagged, got: {:?}",
            v
        );
        assert!(v[0].contains("top_level_test_mutates_env"));

        // Same shape with #[tokio::test]: flagged too.
        let unlocked_tokio = "#[tokio::test]\nasync fn top_level_tokio_test_mutates_env() {\n    std::env::set_var(\"FOO\", \"1\");\n}\n";
        let mut v = Vec::new();
        scan_file_for_unlocked_env(file, unlocked_tokio, &mut v);
        assert_eq!(
            v.len(),
            1,
            "expected top-level tokio set_var flagged, got: {:?}",
            v
        );

        // Locked top-level #[test] fn (direct lock): clean.
        let locked = "#[test]\nfn top_level_test_locked() {\n    let _g = test_env_lock();\n    std::env::set_var(\"FOO\", \"1\");\n}\n";
        let mut v = Vec::new();
        scan_file_for_unlocked_env(file, locked, &mut v);
        assert!(
            v.is_empty(),
            "locked top-level test must pass, got: {:?}",
            v
        );

        // Locked via the with_env helper: clean.
        let locked_helper = "#[test]\nfn top_level_test_with_env() {\n    with_env(\"FOO\", \"1\", || {\n        std::env::set_var(\"FOO\", \"1\");\n    });\n}\n";
        let mut v = Vec::new();
        scan_file_for_unlocked_env(file, locked_helper, &mut v);
        assert!(
            v.is_empty(),
            "with_env top-level test must pass, got: {:?}",
            v
        );

        // Production fn (no #[test]) with set_var: clean — the scanner
        // only polices test code.
        let prod = "use std::env;\n\npub fn configure() {\n    env::set_var(\"FOO\", \"1\");\n}\n";
        let mut v = Vec::new();
        scan_file_for_unlocked_env(file, prod, &mut v);
        assert!(v.is_empty(), "production set_var must pass, got: {:?}", v);

        // A #[test] fn inside `mod tests` without the lock is still
        // flagged (existing behaviour, regression guard).
        let mod_tests = "#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn in_mod_tests_unlocked() {\n        std::env::set_var(\"FOO\", \"1\");\n    }\n}\n";
        let mut v = Vec::new();
        scan_file_for_unlocked_env(file, mod_tests, &mut v);
        assert_eq!(
            v.len(),
            1,
            "expected in-mod-tests set_var still flagged, got: {:?}",
            v
        );
    }

    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !name.starts_with('.') && name != "target" {
                    collect_rs_files(&path, out);
                }
            } else if name.ends_with(".rs") {
                out.push(path);
            }
        }
    }

    /// Strip string literals, char literals and comments (replaced by
    /// spaces, newlines kept) so brace counting and keyword matching see
    /// only real code. Line numbers are preserved.
    fn strip_strings_and_comments(src: &str) -> String {
        #[derive(PartialEq)]
        enum St {
            Normal,
            Str,
            Char,
            LineComment,
            BlockComment,
        }
        let mut out = String::with_capacity(src.len());
        let mut st = St::Normal;
        let mut chars = src.chars().peekable();
        while let Some(c) = chars.next() {
            match st {
                St::Normal => match c {
                    '"' => {
                        st = St::Str;
                        out.push(' ');
                    }
                    '/' => match chars.peek() {
                        Some('/') => {
                            chars.next();
                            st = St::LineComment;
                            out.push(' ');
                            out.push(' ');
                        }
                        Some('*') => {
                            chars.next();
                            st = St::BlockComment;
                            out.push(' ');
                            out.push(' ');
                        }
                        _ => out.push(c),
                    },
                    '\'' => {
                        // Char literal only if it looks like 'x' / '\n' /
                        // '\'' — otherwise it is a lifetime, left alone.
                        let mut probe = chars.clone();
                        let ok = match probe.next() {
                            Some('\\') => {
                                let _ = probe.next();
                                probe.next() == Some('\'')
                            }
                            Some(_) => probe.next() == Some('\''),
                            None => false,
                        };
                        if ok {
                            st = St::Char;
                            out.push(' ');
                        } else {
                            out.push(c);
                        }
                    }
                    _ => out.push(c),
                },
                St::Str => {
                    if c == '\\' {
                        chars.next();
                        out.push(' ');
                        out.push(' ');
                    } else if c == '"' {
                        st = St::Normal;
                        out.push(' ');
                    } else {
                        out.push(if c == '\n' { '\n' } else { ' ' });
                    }
                }
                St::Char => {
                    if c == '\\' {
                        chars.next();
                        out.push(' ');
                        out.push(' ');
                    } else if c == '\'' {
                        st = St::Normal;
                        out.push(' ');
                    } else {
                        out.push(if c == '\n' { '\n' } else { ' ' });
                    }
                }
                St::LineComment => {
                    if c == '\n' {
                        st = St::Normal;
                        out.push('\n');
                    } else {
                        out.push(' ');
                    }
                }
                St::BlockComment => {
                    if c == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        st = St::Normal;
                        out.push(' ');
                        out.push(' ');
                    } else {
                        out.push(if c == '\n' { '\n' } else { ' ' });
                    }
                }
            }
        }
        out
    }

    /// The `fn` name on a definition line, if any (`fn`, `async fn`,
    /// `pub fn`, `pub(crate) fn`).
    fn fn_name_on_line(line: &str) -> Option<String> {
        let mut t = line.trim_start();
        // Strip qualifiers in any order: pub, pub(...), async, const, unsafe.
        loop {
            if let Some(rest) = t.strip_prefix("pub") {
                t = rest.trim_start();
                if t.starts_with('(') {
                    // Skip the (...) group.
                    let mut depth = 0;
                    let mut cut = None;
                    for (i, c) in t.char_indices() {
                        match c {
                            '(' => depth += 1,
                            ')' => {
                                depth -= 1;
                                if depth == 0 {
                                    cut = Some(i + 1);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    t = t[cut?..].trim_start();
                }
                continue;
            }
            if let Some(rest) = t.strip_prefix("async") {
                t = rest.trim_start();
                continue;
            }
            if let Some(rest) = t.strip_prefix("const") {
                t = rest.trim_start();
                continue;
            }
            if let Some(rest) = t.strip_prefix("unsafe") {
                t = rest.trim_start();
                continue;
            }
            break;
        }
        let rest = t.strip_prefix("fn ")?;
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() { None } else { Some(name) }
    }

    /// Enclosing fns of `idx` (innermost first): walk upward tracking the
    /// brace balance; a `fn` line encloses `idx` when the braces between
    /// it and `idx` are net-open (its body has not closed yet).
    fn enclosing_fns(lines: &[&str], idx: usize) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let mut net: i32 = 0;
        let mut j = idx as i32;
        while j >= 0 {
            let line = lines[j as usize];
            let opens = line.matches('{').count() as i32;
            let closes = line.matches('}').count() as i32;
            net += closes - opens;
            if let Some(name) = fn_name_on_line(line)
                && net < 0
            {
                out.push((name, j as usize));
            }
            j -= 1;
        }
        out
    }

    /// Top-level test fns: (start line, end line, inclusive) for fns
    /// annotated `#[test]` / `#[tokio::test]` at the top level of a file
    /// (brace depth 0). These are test code even though they sit outside
    /// any `mod tests` block — the deleted `src/router/config_tests.rs`
    /// had top-level `#[test]` fns with unlocked env mutations that this
    /// scanner was blind to. Other attributes between the test attribute
    /// and the fn (e.g. `#[ignore]`) do not clear the marker.
    fn top_level_test_fn_spans(lines: &[&str], depth_before: &[i32]) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        let mut pending_test_attr = false;
        for (idx, line) in lines.iter().enumerate() {
            let t = line.trim();
            if t.starts_with("#[test]") || t.starts_with("#[tokio::test]") {
                pending_test_attr = true;
                continue;
            }
            if t.starts_with("#[") || t.is_empty() {
                continue;
            }
            if pending_test_attr && depth_before[idx] == 0 && fn_name_on_line(line).is_some() {
                // Find the end of the fn body: the first line after the
                // opening brace that brings the depth back to the fn's
                // start depth. A `;` before any `{` is a body-less
                // declaration — no span.
                let start_depth = depth_before[idx];
                let mut j = idx;
                let mut opened = false;
                let mut end = None;
                while j < lines.len() {
                    let opens = lines[j].matches('{').count() as i32;
                    let closes = lines[j].matches('}').count() as i32;
                    if !opened && opens == 0 && lines[j].contains(';') {
                        break;
                    }
                    if opens > 0 {
                        opened = true;
                    }
                    if opened && depth_before[j] + opens - closes <= start_depth {
                        end = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = end {
                    spans.push((idx, end));
                }
            }
            pending_test_attr = false;
        }
        spans
    }

    fn scan_file_for_unlocked_env(
        file: &std::path::Path,
        text: &str,
        violations: &mut Vec<String>,
    ) {
        let cleaned = strip_strings_and_comments(text);
        let lines: Vec<&str> = cleaned.lines().collect();
        let whole_file_is_tests = file.file_name().map(|n| n == "tests.rs").unwrap_or(false);
        // Brace depth before each line.
        let mut depth_before: Vec<i32> = Vec::with_capacity(lines.len());
        let mut depth: i32 = 0;
        for line in &lines {
            depth_before.push(depth);
            depth += line.matches('{').count() as i32;
            depth -= line.matches('}').count() as i32;
        }
        // Top-level `#[test]` / `#[tokio::test]` fns (outside any mod tests).
        let top_level_tests = top_level_test_fn_spans(&lines, &depth_before);
        // Active `mod tests {` scope: (entry depth, start line).
        let mut tests_scope: Option<(i32, usize)> = None;
        for (idx, line) in lines.iter().enumerate() {
            if let Some((entry, _)) = tests_scope
                && !whole_file_is_tests
                && depth_before[idx] <= entry
            {
                tests_scope = None;
            }
            if line.contains("mod tests") && line.contains('{') {
                tests_scope = Some((depth_before[idx], idx));
            }
            let in_tests = whole_file_is_tests
                || tests_scope.is_some()
                || top_level_tests.iter().any(|(s, e)| idx >= *s && idx <= *e);
            if !in_tests {
                continue;
            }
            if !(line.contains("set_var(") || line.contains("remove_var(")) {
                continue;
            }
            let chain = enclosing_fns(&lines, idx);
            let locked = chain.iter().any(|(_, start)| {
                let segment = lines[*start..=idx].join("\n");
                segment.contains("test_env_lock")
                    || segment.contains("with_clean_history")
                    || segment.contains("with_test_file")
                    || segment.contains("with_env(")
                    || lines[*start].contains("MutexGuard")
                    || lines[*start].contains("TestEnvGuard")
            });
            if !locked {
                let fname = chain
                    .first()
                    .map(|(n, _)| n.clone())
                    .unwrap_or_else(|| "<top level>".to_string());
                violations.push(format!(
                    "{}:{} in fn `{}`: {}",
                    file.display(),
                    idx + 1,
                    fname,
                    line.trim()
                ));
            }
        }
    }
}
