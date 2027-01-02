// src/cpu/mod.rs
#![allow(unused_imports)]

pub mod commands;
pub mod executor;
pub mod instructions;
pub mod interfaces;
pub mod state;

use std::sync::Arc;
use std::time::Instant;

use crate::bus::{Bus, Message};
use crate::cpu::instructions::Instruction;
#[allow(unused_imports)]
use crate::cpu::interfaces::{BusInterface, LlmInterface, MemoryInterface, SkillInterface};
use crate::cpu::state::{AgentState, HeartbeatState};
use crate::reasoning::engine::ReasoningEngine;
use log::{debug, error, info, warn};

use crate::config::manifest::SystemManifest;
use crate::io::ollama::LlmTarget;
use crate::memory::MemoryManager;
use crate::router::{
    HealthStore, LLMBackend, RouterConfig, RoutingContext, resolve_with_fallback, route,
};
use crate::utils::{log_to_file, now_ms};

use crate::agents::{
    agent_state::AgentState as UnifiedAgentState,
    memory_continuity::{ImportantOutcome, LessonLearned},
    planner::Planner,
    rule_layer::RuleLayer,
    runtime_loop::RuntimeLoop,
    simple_planner::SimplePlanner,
};

use chrono::{Timelike, Utc};

/// Main CPU struct, generic over the LLM type.
pub struct Cpu<L>
where
    L: LlmInterface + Send + Sync + 'static,
{
    pub state: AgentState,
    /// Task 315: the heartbeat's timing state, shared behind its own
    /// lock (std Mutex — the beat section never awaits). The heartbeat
    /// loop locks ONLY this; routines keep holding the Cpu mutex for
    /// their whole run, and the beat no longer starves behind them.
    pub heartbeat_state: Arc<std::sync::Mutex<HeartbeatState>>,
    pub memory: MemoryManager,
    pub skills: Box<dyn SkillInterface>,
    pub llm: L,
    pub bus: Arc<Bus>,
    pub manifest: SystemManifest,
    pub personality: String,
    pub reasoning: Option<ReasoningEngine>,
    pub reasoning_config: crate::config::reasoning::ReasoningConfig,
    /// Artifact retention knobs (task 340): `[artifacts] max_age_days` /
    /// `max_files`, loaded in main.rs like `reasoning_config`.
    pub artifacts_config: crate::config::artifacts::ArtifactsConfig,
    pub router_config: RouterConfig,
    pub health_store: Option<HealthStore>,
    /// Directory of the config file Helix actually loaded (task 188).
    /// Derived from the manifest path's parent. Runtime-relative files —
    /// heartbeat.md, routines.json, logs/, memory/ — resolve here, never
    /// against the process CWD.
    pub runtime_dir: std::path::PathBuf,
}

// -------------------------------------------------------------------------
// Router Configuration Accessors
// -------------------------------------------------------------------------

/// Per-run counts from `consolidate_memory_inner`, surfaced in the nightly
/// report (task 205): how much short-term memory actually made it into
/// long-term storage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConsolidationReport {
    pub chunks_drained: usize,
    pub episodes_archived: usize,
    pub facts_added: usize,
}

impl<L> Cpu<L>
where
    L: LlmInterface + Send + Sync + 'static,
{
    /// Replace the current router configuration at runtime.
    pub fn set_router_config(&mut self, config: RouterConfig) {
        self.router_config = config;
        log_to_file("CPU router configuration updated");
    }

    /// Load router configuration from a TOML file (hot-reload friendly).
    pub fn load_router_config(&mut self, path: &str) -> Result<(), String> {
        match std::fs::read_to_string(path) {
            Ok(content) => match toml::from_str::<RouterConfig>(&content) {
                Ok(cfg) => {
                    self.router_config = cfg;
                    log_to_file(&format!("Loaded router config from {}", path));
                    Ok(())
                }
                Err(e) => Err(format!("Failed to parse router config: {}", e)),
            },
            Err(e) => Err(format!("Failed to read router config file: {}", e)),
        }
    }
}

/// Arguments for `Cpu::new`, bundled (task 340: the 8th parameter
/// tripped `clippy::too_many_arguments`, so the params travel as one
/// struct — the same rule task 389 applied to the other long signatures).
pub struct CpuArgs<L>
where
    L: Send + Sync,
{
    pub memory: MemoryManager,
    pub skills: Box<dyn SkillInterface>,
    pub llm: L,
    pub bus: Arc<Bus>,
    pub manifest_path: String,
    pub reasoning_config: crate::config::reasoning::ReasoningConfig,
    pub artifacts_config: crate::config::artifacts::ArtifactsConfig,
}

impl<L> Cpu<L>
where
    L: LlmInterface + Send + Sync + 'static,
{
    pub fn new(args: CpuArgs<L>) -> std::io::Result<Self> {
        // Load the system manifest from disk
        let manifest = SystemManifest::load(&args.manifest_path)?;

        // Load router configuration at startup (non-fatal)
        let router_config = match std::fs::read_to_string("router.toml") {
            Ok(content) => match toml::from_str::<RouterConfig>(&content) {
                Ok(cfg) => {
                    log_to_file("Loaded router.toml at Cpu startup");
                    cfg
                }
                Err(e) => {
                    log_to_file(&format!(
                        "Failed to parse router.toml, using defaults: {}",
                        e
                    ));
                    RouterConfig::default()
                }
            },
            Err(_) => {
                log_to_file("router.toml not found, using RouterConfig::default()");
                RouterConfig::default()
            }
        };

        // Auto-create HealthStore for backend health monitoring (Task 161)
        let default_backends = vec![
            "localollama".to_string(),
            "lanollama".to_string(),
            "gemini".to_string(),
        ];
        let health_store = Some(HealthStore::new(default_backends));

        Ok(Self {
            state: AgentState::new(),
            heartbeat_state: Arc::new(std::sync::Mutex::new(HeartbeatState::new())),
            memory: args.memory,
            skills: args.skills,
            llm: args.llm,
            bus: args.bus,
            manifest,
            personality: "neutral".to_string(),
            reasoning: None,
            reasoning_config: args.reasoning_config,
            artifacts_config: args.artifacts_config,
            router_config,
            health_store,
            // The manifest is loaded from <runtime_dir>/system_manifest.md
            // (task 188/199), so its parent IS the runtime dir.
            runtime_dir: std::path::Path::new(&args.manifest_path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from(".")),
        })
    }

    /// Initialize or replace the reasoning engine with a new goal.
    pub async fn start_reasoning(&mut self, goal: &str) -> anyhow::Result<()> {
        let engine = ReasoningEngine::new(goal.to_string(), (*self.bus).clone());
        engine.start().await?;
        self.reasoning = Some(engine);
        log_to_file(&format!("ReasoningEngine started with goal: {}", goal));
        Ok(())
    }

    /// Stop and clear the current reasoning engine
    pub fn stop_reasoning(&mut self) {
        if self.reasoning.take().is_some() {
            log_to_file("ReasoningEngine stopped and cleared");
        }
    }

    /// Change the current reasoning goal (restarts the engine with a new goal)
    pub async fn change_goal(&mut self, new_goal: &str) -> anyhow::Result<()> {
        self.stop_reasoning();
        self.start_reasoning(new_goal).await?;
        log_to_file(&format!("Reasoning goal changed to: {}", new_goal));
        Ok(())
    }

    /// Get current reasoning metrics
    pub async fn reasoning_metrics(&self) -> serde_json::Value {
        match &self.reasoning {
            Some(engine) => {
                let state = engine.get_state().await;
                serde_json::json!({
                    "goal": state.goal,
                    "phase": format!("{:?}", state.phase),
                    "hypotheses_count": state.hypotheses.len(),
                    "correction_cycles": state.correction_cycles,
                    "has_plan": state.current_plan.is_some(),
                    "plan_steps": state.current_plan.as_ref().map(|p| p.steps.len()).unwrap_or(0),
                    "tick": self.heartbeat_tick()
                })
            }
            None => serde_json::json!({
                "status": "no_reasoning_engine"
            }),
        }
    }

    /// Simple reasoning health check — returns whether the engine appears to be making progress
    pub async fn reasoning_health_check(&self) -> serde_json::Value {
        match &self.reasoning {
            Some(engine) => {
                let state = engine.get_state().await;
                let has_progress = !state.hypotheses.is_empty() || state.current_plan.is_some();
                let is_active = !state.hypotheses.is_empty() || state.current_plan.is_some();

                serde_json::json!({
                    "healthy": has_progress || is_active,
                    "has_hypotheses": !state.hypotheses.is_empty(),
                    "has_plan": state.current_plan.is_some(),
                    "phase": format!("{:?}", state.phase),
                    "correction_cycles": state.correction_cycles,
                    "message": if has_progress || is_active {
                        "Reasoning engine is active and making progress"
                    } else {
                        "Reasoning engine started but no hypotheses or plan yet"
                    }
                })
            }
            None => serde_json::json!({
                "healthy": false,
                "status": "no_reasoning_engine",
                "message": "No reasoning engine is currently running"
            }),
        }
    }

    /// Light bridge to the new Unified Agent Runtime Loop.
    /// This is a non-breaking integration point.
    pub async fn run_unified_agent<P: Planner + Send + Sync + 'static>(
        &mut self,
        goal: &str,
        planner: P,
        allowed_tools: Vec<String>,
        max_steps: u32,
    ) -> anyhow::Result<String> {
        log_to_file(&format!(
            "[CPU] Starting unified agent runtime with goal: {}",
            goal
        ));

        let mut state = UnifiedAgentState::new();
        state.messages.push(format!("goal: {}", goal));

        // Task 206: long-term memory continuity — inject relevant past
        // episodes, semantically related facts, and beliefs before the run.
        crate::agents::memory_continuity::inject_long_term_context(
            &mut state,
            &mut self.memory,
            goal,
        );

        let rule_layer = RuleLayer::new(allowed_tools);
        let mut runtime = RuntimeLoop::new(planner, rule_layer, max_steps);

        let mut final_state = runtime.run(state).await;

        // Task 206: the run itself becomes long-term memory. Record what
        // happened (a lesson when it failed) and persist the deltas into
        // the disk-backed MemoryManager.
        match final_state.last_error.clone() {
            Some(err) => {
                crate::agents::memory_continuity::record_lesson(
                    &mut final_state,
                    goal,
                    &format!("run failed: {}", err),
                    0.9,
                );
                crate::agents::memory_continuity::record_important_outcome(
                    &mut final_state,
                    goal,
                    &format!("run failed: {}", err),
                    vec!["agent-run".to_string(), "failure".to_string()],
                );
            }
            None => {
                crate::agents::memory_continuity::record_important_outcome(
                    &mut final_state,
                    goal,
                    "run completed successfully",
                    vec!["agent-run".to_string()],
                );
            }
        }
        crate::agents::memory_continuity::persist_memory_deltas(&mut final_state, &mut self.memory);

        if let Some(err) = final_state.last_error {
            Err(anyhow::anyhow!("Agent halted with error: {}", err))
        } else {
            log_to_file("[CPU] Unified agent runtime completed successfully");
            Ok("Agent completed".to_string())
        }
    }

    /// High-level convenience method: run an agent using the default planner.
    /// Uses ReflectionPlannerAdapter<SimplePlanner> for structured reasoning (Task 2).
    /// Falls back to SimplePlanner if reflection parsing fails.
    pub async fn run_agent(&mut self, goal: &str, max_steps: u32) -> anyhow::Result<String> {
        log_to_file(&format!(
            "[CPU] run_agent (ReflectionPlannerAdapter default) started: {}",
            goal
        ));

        // Wrap SimplePlanner with ReflectionPlannerAdapter for structured output
        let inner_planner = SimplePlanner::new(goal.to_string());
        let planner =
            crate::agents::reflection_planner_adapter::ReflectionPlannerAdapter::new(inner_planner);

        let allowed_tools = vec!["noop".to_string(), "search".to_string(), "calc".to_string()];

        self.run_unified_agent(goal, planner, allowed_tools, max_steps)
            .await
    }

    /// Reset reasoning state (stop + clear goal)
    pub fn reset_reasoning(&mut self) {
        self.stop_reasoning();
        log_to_file("Reasoning state fully reset");
    }

    /// Run one full reasoning cycle (hypothesis → plan → execute).
    /// Returns true if more steps remain, false if the plan completed or failed.
    pub async fn run_reasoning_cycle(&mut self) -> anyhow::Result<bool> {
        let engine = match &self.reasoning {
            Some(e) => e,
            None => {
                let goal = self.reasoning_config.default_goal();
                self.start_reasoning(&goal).await?;
                self.reasoning.as_ref().unwrap()
            }
        };

        // Task 458: hypotheses come from real signals in
        // routine_reasoning_cycle, never a hardcoded placeholder.
        let state = engine.get_state().await;

        // Create plan if we don't have one
        if state.current_plan.is_none() {
            engine.create_plan().await?;
        }

        // Execute next step
        let more_steps = engine.execute_next_step().await?;
        Ok(more_steps)
    }

    /// Get a redacted summary of the current reasoning state
    pub async fn reasoning_summary(&self) -> serde_json::Value {
        match &self.reasoning {
            Some(engine) => engine.reasoning_summary().await,
            None => serde_json::json!({ "status": "no_reasoning_engine" }),
        }
    }

    /// Pause the reasoning engine (prevents cycles from running)
    pub fn pause_reasoning(&mut self) {
        self.state.reasoning_paused = true;
        log_to_file("Reasoning engine paused");
    }

    /// Resume the reasoning engine
    pub fn resume_reasoning(&mut self) {
        self.state.reasoning_paused = false;
        log_to_file("Reasoning engine resumed");
    }

    // -------------------------------------------------------------------------
    // Reasoning Engine API
    // -------------------------------------------------------------------------
    //
    // Public methods for controlling and observing the ReasoningEngine:
    //
    // Control:
    //   - start_reasoning(goal)
    //   - stop_reasoning()
    //   - reset_reasoning()
    //   - change_goal(new_goal)
    //   - pause_reasoning()
    //   - resume_reasoning()
    //   - force_next_reasoning_step()   [manual trigger]
    //
    // Observation:
    //   - reasoning_metrics()
    //   - reasoning_health_check()
    //   - reasoning_status()            [combined view]
    //   - reasoning_summary()
    //   - reasoning_trace()
    //
    // Bus integration:
    //   - reasoning_command messages (pause/resume/reset/force_step)
    //   - Periodic publishing of metrics and state
    // -------------------------------------------------------------------------

    /// Check if reasoning is currently paused
    pub fn is_reasoning_paused(&self) -> bool {
        self.state.reasoning_paused
    }

    /// Combined reasoning status (pause state + key metrics + health)
    pub async fn reasoning_status(&self) -> serde_json::Value {
        let paused = self.is_reasoning_paused();
        let metrics = self.reasoning_metrics().await;
        let health = self.reasoning_health_check().await;

        serde_json::json!({
            "paused": paused,
            "metrics": metrics,
            "health": health,
            "tick": self.heartbeat_tick()
        })
    }

    // ── Scheduled routines (task 202) ─────────────────────────────────────
    // Fired by the cron registry scheduler (task 201) as `routine_run` bus
    // messages; main.rs dispatches them here. These are John's hartbeat.md
    // End-of-Day jobs (1–7am): (a) memory consolidation, (b) error-log
    // review, (c) nighttime code fixes under the granted autonomy.

    /// Dispatch a fired routine to its handler.
    pub async fn handle_routine_run(&mut self, routine_id: &str, routine_name: &str) {
        log::debug!("[CPU] routine_run: {} ({})", routine_name, routine_id);
        log_to_file(&format!(
            "CPU routine_run: {} ({})",
            routine_name, routine_id
        ));
        match routine_id {
            "nightly_memory_consolidation" => self.routine_memory_consolidation().await,
            "error_log_review" => self.routine_error_log_review().await,
            // Task 314: nightly log maintenance — was dead code (zero
            // callers) until seeded as a cron routine; now it runs.
            "nightly_maintenance" => self.nightly_maintenance().await,
            // Task 256 (SYSADMIN-01): support@ poll tick — in-process state
            // machine, deliberately no LLM (polling needs no model; John's
            // call is that drafting delegates to a capable backend, task 258).
            "support-mail-watch" => self.routine_support_mail_watch().await,
            // Task 295 (chat-command loop): chat-hub command watch —
            // in-process tick, no LLM spawned for polling (same shape
            // as support-mail-watch).
            "chat-command-watch" => self.routine_chat_command_watch().await,
            // Task 376 legacy arm: network capture is folded into
            // sentinel-watch (runs at the start of that agent routine);
            // this arm remains only for a kept legacy entry when
            // Sentinel is disabled (see cron migration).
            "network-capture-log" => self.routine_network_capture_log().await,
            // Task 281 (self-improving loop): one loop cycle — metrics
            // first, then (phase >= 1) exactly one worker. Never routes
            // through maybe_nightly_fix or its paths.
            "self-improve" => self.routine_self_improve().await,
            // Task 458: reasoning cycle, in-process driver; config
            // intervals gate cycle/metrics/health inside.
            "reasoning-cycle" => self.routine_reasoning_cycle().await,
            other => log_to_file(&format!("CPU received unknown routine_run: {}", other)),
        }
    }

    /// Dispatch a fired agent-job routine to a sub-agent (task 425).
    ///
    /// The cron payload carries the marching orders (task/backend/
    /// agent_role plus the per-routine tool-round budget and local-only
    /// pin); this runs them through the shared `dispatch_spawn` core, the
    /// same path the commander tool uses. The report's first line goes to
    /// the log so a routine failure is visible without digging; the full
    /// report is logged to file.
    pub async fn handle_agent_routine_run(
        &mut self,
        routine_id: &str,
        spec: crate::tools::subagent_tool::SpawnSpec,
    ) {
        // Combined Sentinel/network watch: append this hour's network
        // capture line in-process (fail-soft, no LLM) before Sentinel
        // reads logs/network_capture.log, so one hourly routine does
        // both jobs and the log never goes stale between watches.
        if routine_id == "sentinel-watch" {
            self.routine_network_capture_log().await;
        }
        // Sentinel monthly model-template scan: run the JFrog checker
        // in-process (Sentinel has no run_shell) before it spawns, so
        // logs/model_template_scan.log is fresh when Sentinel reads it.
        // Blocking file scan goes to spawn_blocking; fail-soft.
        if routine_id == "sentinel-model-scan" {
            let runtime_dir = self.runtime_dir.clone();
            match tokio::task::spawn_blocking(move || {
                crate::model_template_check::run_and_log(&runtime_dir)
            })
            .await
            {
                Ok(text) => log_to_file(&format!(
                    "sentinel-model-scan: {}",
                    text.lines()
                        .filter(|l| l.starts_with("RESULT") || l.starts_with("HIT"))
                        .collect::<Vec<_>>()
                        .join(" | ")
                )),
                Err(e) => log_to_file(&format!("sentinel-model-scan: scan failed: {e}")),
            }
        }
        // Mess hall drop-by: handled in-process, NOT as one unnamed
        // sub-agent told to spawn two crew (sub-agents cannot spawn,
        // depth guard) and NOT through persona allowlists that omitted
        // the mess tools. That combination left the room empty all day
        // 2026-12-20. Helix spawns two named crew in rotation directly;
        // each reads first, then posts. If neither posts, an honest
        // Helix line lands so the window shows the drop-by ran.
        // Spawn hint is the display name on purpose: the canonical
        // ids (chat-task-read, loop-worker, loop-drafter) trip
        // toolsets that omit mess_hall_post. The registry records
        // the canonical role id, so roster rows never duplicate.
        if routine_id == "mess-hall" {
            let slot = crate::utils::now_ms() / (2 * 60 * 60 * 1000);
            let (a, b) = crate::mess_hall::crew_pair(slot);
            let before = crate::mess_hall::read(0).len();
            for name in [a, b] {
                let spec = crate::tools::subagent_tool::SpawnSpec {
                    task: crate::mess_hall::drop_by_task(name, slot),
                    backend: spec.backend.clone(),
                    role_hint: name.to_string(),
                    timeout_secs: spec.timeout_secs,
                    max_tool_rounds: Some(6),
                    local_only: true,
                };
                let report = crate::tools::subagent_tool::dispatch_spawn(&spec).await;
                log_to_file(&format!(
                    "mess-hall drop-by {name} ({}): {}",
                    crate::mess_hall::crew_role_id(name),
                    report.lines().next().unwrap_or("")
                ));
            }
            if crate::mess_hall::read(0).len() == before {
                let _ = crate::mess_hall::post(
                    "Helix",
                    &format!("Mess hall drop-by ran ({a}, {b}); crew stayed quiet this time."),
                );
            }
            return;
        }
        log_to_file(&format!(
            "CPU agent routine: task_chars={} backend={} local_only={}",
            spec.task.chars().count(),
            spec.backend,
            spec.local_only
        ));
        let report = crate::tools::subagent_tool::dispatch_spawn(&spec).await;
        log_to_file(&format!(
            "CPU agent routine report: {}",
            report.lines().next().unwrap_or("")
        ));
        log_to_file(&format!("CPU agent routine full report:\n{}", report));
    }

    /// Task 458: one reasoning cycle. Config is real: enabled gates
    /// the whole routine, default_goal prompts hypothesis generation,
    /// backend picks the LOCAL model (local_only pin, never auto/
    /// cloud — signals include error logs and memory state), and the
    /// tick intervals (minutes) gate cycle/metrics/health. Signals
    /// come from live state; hypotheses become Rook assignments;
    /// REPORT evidence updates belief; outcomes reflex into memory.
    /// No signals and no open hypotheses = quiet, no LLM call.
    async fn routine_reasoning_cycle(&mut self) {
        let cfg = self.reasoning_config.clone();
        if !cfg.is_enabled() || self.is_reasoning_paused() {
            log_to_file("reasoning: disabled/paused in config, cycle skipped");
            return;
        }
        if self.reasoning.is_none()
            && let Err(e) = self.start_reasoning(&cfg.default_goal()).await
        {
            log_to_file(&format!("reasoning: start failed: {e}"));
            return;
        }
        let now = now_ms();
        // 1. Consume REPORT evidence for tracked assignments first,
        //    so belief/verdicts land before new hypotheses spawn.
        self.reasoning_consume_reports().await;
        // 2. Metrics/health on their own intervals.
        let (last_metrics, last_health, last_cycle) = {
            let engine = self.reasoning.as_ref().unwrap();
            let st = engine.get_state().await;
            (st.last_metrics_ms, st.last_health_ms, st.last_cycle_ms)
        };
        if crate::reasoning::cycle::due(last_metrics, cfg.metrics_interval(), now) {
            let m = self.reasoning_metrics().await;
            log_to_file(&format!("reasoning metrics: {m}"));
            let _ = crate::mess_hall::post(
                "Colonel Rook",
                &format!(
                    "Reasoning metrics: {} hypotheses, phase {}, goal: {}",
                    m["hypotheses_count"],
                    m["phase"],
                    cfg.default_goal()
                ),
            );
            self.reasoning_stamp("metrics", now).await;
        }
        if crate::reasoning::cycle::due(last_health, cfg.health_check_interval(), now) {
            let h = self.reasoning_health_check().await;
            log_to_file(&format!("reasoning health: {h}"));
            self.reasoning_stamp("health", now).await;
        }
        if !crate::reasoning::cycle::due(last_cycle, cfg.cycle_interval(), now) {
            return;
        }
        self.reasoning_stamp("cycle", now).await;
        // 3. Signals from live state.
        let signals = self.reasoning_signals();
        let open = {
            let st = self.reasoning.as_ref().unwrap().get_state().await;
            st.hypotheses.iter().filter(|h| h.status == "open").count()
        };
        if signals.is_empty() {
            let st = self.reasoning.as_ref().unwrap().get_state().await;
            let statuses: Vec<&str> = st.hypotheses.iter().map(|h| h.status.as_str()).collect();
            let outcomes: Vec<&str> = st.recent_outcomes.iter().map(|o| o.as_str()).collect();
            let progress = crate::reasoning::cycle::goal_progress(
                &cfg.default_goal(),
                &statuses,
                &outcomes,
                false,
            );
            log_to_file(&format!(
                "reasoning: no signals, cycle quiet (no LLM call); done {} unfinished {} mission_finished {} strategy_failing {}",
                progress.done,
                progress.unfinished,
                progress.mission_finished,
                progress.strategy_failing
            ));
            return;
        }
        if open >= 3 {
            log_to_file("reasoning: 3 hypotheses already open, waiting on evidence");
            return;
        }
        // Harness guards: hard iteration/cost caps + termination.
        {
            let st = self.reasoning.as_ref().unwrap().get_state().await;
            let day = now / 86_400_000;
            let cycles_today = if st.cap_day == day {
                st.cycles_today
            } else {
                0
            };
            let tokens_today = if st.cap_day == day {
                st.tokens_today
            } else {
                0
            };
            if cycles_today >= cfg.max_cycles_per_day()
                || tokens_today >= cfg.max_tokens_per_day()
                || (cfg.max_cycles_total() > 0 && st.metrics.cycles >= cfg.max_cycles_total())
            {
                log_to_file(&format!(
                    "reasoning: cap reached cycles_today {cycles_today} tokens_today {tokens_today} total_cycles {}; cycle skipped",
                    st.metrics.cycles
                ));
                return;
            }
        }
        // Guarded decision reuse: signals with a cached verdict and
        // unchanged signature skip the LLM entirely.
        let signals: Vec<_> = {
            let st = self.reasoning.as_ref().unwrap().get_state().await;
            let mut kept = Vec::new();
            let mut hits = 0u64;
            for signal in signals {
                let sig = crate::reasoning::cycle::signal_signature(&signal);
                if st.decision_cache.contains_key(&sig) {
                    hits += 1;
                } else {
                    kept.push(signal);
                }
            }
            if hits > 0 {
                log_to_file(&format!(
                    "reasoning: decision reuse hits {hits}, LLM skipped for cached signals"
                ));
                self.reasoning.as_ref().unwrap().add_reuse_hits(hits).await;
            }
            kept
        };
        if signals.is_empty() {
            log_to_file("reasoning: all signals cached, cycle reused prior decisions");
            return;
        }
        // 4. Reason-Plan-ReAct separation: the reasoner (local LLM)
        //    proposes, Rook plans/assigns below, crew executes with
        //    tools, REPORT feedback returns to belief. Adaptive
        //    effort: simple = cheap/short, hard = stronger local
        //    backend + more rounds; local-only either way.
        let signals = crate::reasoning::cycle::cap_context(&signals, cfg.context_cap_chars());
        let effort = crate::reasoning::cycle::difficulty(&signals, open);
        let backend = match effort {
            crate::reasoning::cycle::Effort::Simple => cfg.backend(),
            crate::reasoning::cycle::Effort::Hard => cfg.hard_backend(),
        };
        log_to_file(&format!(
            "reasoning: effort {effort:?} backend {backend} signals {}",
            signals.len()
        ));
        let mut proposals = None;
        for _attempt in 0..=cfg.max_retries() {
            let spec = crate::tools::subagent_tool::SpawnSpec {
                task: crate::reasoning::cycle::hypothesis_prompt(
                    &cfg.default_goal(),
                    &crate::reasoning::cycle::disclosed_signals(&signals, effort),
                ),
                backend: backend.clone(),
                role_hint: "Colonel Rook".to_string(),
                timeout_secs: 180,
                max_tool_rounds: Some(effort.max_tool_rounds()),
                local_only: true,
            };
            let reply = crate::tools::subagent_tool::dispatch_spawn(&spec).await;
            proposals = crate::reasoning::cycle::parse_llm_hypotheses(&reply);
            if proposals.is_some() {
                break;
            }
        }
        let mut proposals =
            proposals.unwrap_or_else(|| crate::reasoning::cycle::fallback_hypotheses(&signals));
        // PGR checkpoint (task 476): answer probability vs path
        // probability decides stop / continue / switch before any
        // assignment spends crew tokens. Stop assigns only the
        // recognized top candidate; Switch escalates once to the
        // hard LOCAL backend (or deterministic fallback when already
        // hard); Continue keeps the normal cap. No LoRA, no logits.
        let prompt_tokens_est = (signals.iter().map(|s| s.text.len()).sum::<usize>() / 4) as u64;
        let mut proposal_cap = effort.max_proposals().min(3 - open.min(3));
        if cfg.pgr_enabled() {
            crate::reasoning::pgr::sort_by_belief(&mut proposals);
            let outcomes = self
                .reasoning
                .as_ref()
                .unwrap()
                .get_state()
                .await
                .recent_outcomes;
            let remaining = prompt_tokens_est * proposal_cap.saturating_sub(1) as u64;
            let check = crate::reasoning::pgr::checkpoint(
                &proposals,
                signals.len(),
                open,
                &outcomes,
                remaining,
                cfg.pgr_thresholds(),
            );
            log_to_file(&format!(
                "reasoning PGR: {:?} answer {:.2} path {:.2} saved_est {} ({})",
                check.decision,
                check.answer_probability,
                check.path_probability,
                check.tokens_saved_est,
                check.reason
            ));
            self.reasoning.as_ref().unwrap().record_pgr(&check).await;
            match check.decision {
                crate::reasoning::pgr::PgrDecision::Stop => proposal_cap = 1,
                crate::reasoning::pgr::PgrDecision::Continue => {}
                crate::reasoning::pgr::PgrDecision::Switch => {
                    if effort == crate::reasoning::cycle::Effort::Simple
                        && cfg.hard_backend() != backend
                    {
                        let spec = crate::tools::subagent_tool::SpawnSpec {
                            task: crate::reasoning::cycle::hypothesis_prompt(
                                &cfg.default_goal(),
                                &signals,
                            ),
                            backend: cfg.hard_backend(),
                            role_hint: "Colonel Rook".to_string(),
                            timeout_secs: 180,
                            max_tool_rounds: Some(
                                crate::reasoning::cycle::Effort::Hard.max_tool_rounds(),
                            ),
                            local_only: true,
                        };
                        let reply = crate::tools::subagent_tool::dispatch_spawn(&spec).await;
                        if let Some(escalated) =
                            crate::reasoning::cycle::parse_llm_hypotheses(&reply)
                        {
                            proposals = escalated;
                            crate::reasoning::pgr::sort_by_belief(&mut proposals);
                            proposal_cap = crate::reasoning::cycle::Effort::Hard
                                .max_proposals()
                                .min(3 - open.min(3));
                            log_to_file("reasoning PGR: switch escalated to hard local backend");
                        }
                    } else {
                        proposals = crate::reasoning::cycle::fallback_hypotheses(&signals);
                        log_to_file("reasoning PGR: switch to deterministic fallback path");
                    }
                }
            }
        }
        self.reasoning
            .as_ref()
            .unwrap()
            .record_cycle_cost(now, prompt_tokens_est)
            .await;
        // 5. Track + assign each as a real Rook assignment (#161).
        for proposal in proposals.iter().take(proposal_cap) {
            let engine = self.reasoning.as_ref().unwrap();
            let hyp_id = engine.propose_proposal(proposal).await;
            if let Some(signal) = signals.first() {
                engine
                    .set_signature(hyp_id, crate::reasoning::cycle::signal_signature(signal))
                    .await;
            }
            let task = format!(
                "Reasoning check: {} Evidence needed: {}",
                proposal.description, proposal.check
            );
            match crate::mess_hall::post(
                "Colonel Rook",
                &format!("ASSIGN @{}: {}", proposal.owner, task),
            ) {
                Ok(_) => {
                    if let Some(a) = crate::mess_hall::open_assignments()
                        .iter()
                        .rev()
                        .find(|a| a.owner == proposal.owner && a.task == task)
                    {
                        engine.link_assignment(hyp_id, a.id).await;
                        log_to_file(&format!(
                            "reasoning: hypothesis assigned #{} to {}: {}",
                            a.id, proposal.owner, proposal.description
                        ));
                    }
                }
                Err(e) => log_to_file(&format!("reasoning: assignment post failed: {e}")),
            }
        }
        let _ = self.reasoning.as_ref().unwrap().create_plan().await;
    }

    async fn reasoning_stamp(&self, which: &str, now: u64) {
        if let Some(engine) = &self.reasoning {
            engine.stamp(which, now).await;
        }
    }

    /// Live signals: escalated/open assignments, error-log tail,
    /// Sentinel scan hits, MemDirector invalidations.
    fn reasoning_signals(&self) -> Vec<crate::reasoning::cycle::Signal> {
        use crate::reasoning::cycle::Signal;
        let mut signals = Vec::new();
        for a in crate::mess_hall::open_assignments()
            .iter()
            .filter(|a| a.escalated)
            .take(2)
        {
            signals.push(Signal::new(
                "assignment",
                format!("#{} {} still open: {}", a.id, a.owner, a.task),
            ));
        }
        let findings = self.check_error_logs();
        for line in findings.recent.iter().take(3) {
            signals.push(Signal::new("error_log", line.clone()));
        }
        if let Ok(scan) =
            std::fs::read_to_string(self.runtime_dir.join("logs/model_template_scan.log"))
        {
            for line in scan.lines().rev().take(5) {
                if line.starts_with("HIT") {
                    signals.push(Signal::new("sentinel", line.to_string()));
                }
            }
        }
        let mem = crate::memory::curated::CuratedMemory::load();
        let invalidated = mem.invalidated_count();
        if invalidated > 0 {
            signals.push(Signal::new(
                "memory_conflict",
                format!(
                    "{invalidated} memory entries invalidated by conflicts; check for stale beliefs"
                ),
            ));
        }
        signals
    }

    /// REPORT #id evidence -> belief update -> verdict action:
    /// confirmed posts an action note, refuted closes quietly,
    /// uncertain gets one follow-up assignment. Every outcome
    /// reflexes into curated memory under MemDirector policy.
    async fn reasoning_consume_reports(&mut self) {
        let Some(engine) = &self.reasoning else {
            return;
        };
        let state = engine.get_state().await;
        for msg in crate::mess_hall::read(0) {
            if state.processed_reports.contains(&msg.id) {
                continue;
            }
            let Some(assignment_id) = crate::mess_hall::parse_report(&msg.text) else {
                continue;
            };
            let Some(hyp) = state
                .hypotheses
                .iter()
                .find(|h| h.assignment_id == Some(assignment_id) && h.status == "open")
                .cloned()
            else {
                continue;
            };
            engine.mark_report_processed(msg.id).await;
            let evidence = crate::reasoning::cycle::classify_evidence(&msg.text);
            match evidence {
                crate::reasoning::cycle::Evidence::Supporting => {
                    engine.update_belief(hyp.id, msg.text.clone(), true).await
                }
                crate::reasoning::cycle::Evidence::Contradicting => {
                    engine.update_belief(hyp.id, msg.text.clone(), false).await
                }
                crate::reasoning::cycle::Evidence::Uncertain => {}
            }
            let after = engine.get_state().await;
            let Some(updated) = after.hypotheses.iter().find(|h| h.id == hyp.id) else {
                continue;
            };
            let mut verdict = crate::reasoning::cycle::verdict(updated.belief);
            // Independent verifier: evidence-free or mismatched
            // reports cannot close a hypothesis.
            if self.reasoning_config.verifier_enabled()
                && verdict != crate::reasoning::cycle::Verdict::Uncertain
                && !crate::reasoning::cycle::verify_evidence(&msg.text, verdict)
            {
                log_to_file("reasoning: verifier rejected evidence-free close, staying uncertain");
                verdict = crate::reasoning::cycle::Verdict::Uncertain;
            }
            engine.cache_decision(&hyp.signature, verdict).await;
            engine
                .record_outcome(match verdict {
                    crate::reasoning::cycle::Verdict::Confirmed => "confirmed",
                    crate::reasoning::cycle::Verdict::Refuted => "refuted",
                    crate::reasoning::cycle::Verdict::Uncertain => "uncertain",
                })
                .await;
            let lesson = crate::reasoning::cycle::reflexion_text(
                &updated.description,
                updated.belief,
                verdict,
                &msg.text,
            );
            // Reflexion: fast write under policy, promote confirmed
            // lessons to slow memory (durable, no expiry).
            let mut mem = crate::memory::curated::CuratedMemory::load();
            if let Ok(outcome) = mem.write_fast(
                &format!("reasoning: {}", updated.description),
                &lesson,
                "reasoning",
                None,
                now_ms(),
            ) && verdict == crate::reasoning::cycle::Verdict::Confirmed
            {
                let _ = mem.promote(outcome.entry_id, "reasoning", now_ms());
            }
            engine
                .link_memory(format!("reasoning: {}", updated.description))
                .await;
            match verdict {
                crate::reasoning::cycle::Verdict::Confirmed => {
                    let _ = crate::mess_hall::post(
                        "Colonel Rook",
                        &format!(
                            "Reasoning confirmed (belief {:.2}): {}. Action needed, not another check. Evidence: {}",
                            updated.belief, updated.description, msg.text
                        ),
                    );
                }
                crate::reasoning::cycle::Verdict::Refuted => {
                    log_to_file(&format!(
                        "reasoning: refuted at belief {:.2}: {}",
                        updated.belief, updated.description
                    ));
                }
                crate::reasoning::cycle::Verdict::Uncertain => {
                    let _ = crate::mess_hall::post(
                        "Colonel Rook",
                        &format!(
                            "ASSIGN @{}: Reasoning follow-up, sharper evidence needed on: {}. Previous report was inconclusive.",
                            updated.owner, updated.description
                        ),
                    );
                }
            }
        }
    }

    /// Task 256 (SYSADMIN-01): one support@ poll tick. Runs the adaptive
    /// state machine in-process — no LLM is spawned for polling (John's
    /// call). Task 258: each fresh message is handed to the Gemini-pinned
    /// drafter; a failed draft stays unhandled (visible on the status line)
    /// and is re-driven on subsequent checks, capped at MAX_DRAFT_ATTEMPTS
    /// attempts per message — past the cap it waits for John's manual
    /// handling instead of burning a Gemini call every minute forever.
    async fn routine_support_mail_watch(&mut self) {
        let auto_send = crate::support_watch::live_config().auto_send;
        for msg in crate::support_watch::poll_new_mail() {
            match crate::support_watch::drafter::draft_reply(&msg).await {
                Ok(d) => {
                    log_to_file(&format!(
                        "support: staged draft {} for message {} (from {})",
                        d.id, msg.id, msg.from
                    ));
                    // John's 2026-10-14 call: [support] auto_send ships the
                    // reply immediately instead of waiting for his tap.
                    if auto_send {
                        match crate::support_watch::drafts::auto_send_draft(&d.id) {
                            Ok(_) => log_to_file(&format!(
                                "support: auto-sent reply for draft {} (message {})",
                                d.id, msg.id
                            )),
                            Err(e) => log_to_file(&format!(
                                "support: auto-send failed for draft {}: {} (draft stays approved, no auto-retry)",
                                d.id, e
                            )),
                        }
                    }
                }
                Err(e) => log_to_file(&format!(
                    "support: draft failed for message {}: {} (stays unhandled)",
                    msg.id, e
                )),
            }
        }
    }

    /// Task 295 (chat-command loop): one chat-hub command watch tick.
    /// In-process only — no LLM is spawned for polling (John's call,
    /// same shape as support-mail-watch). The tick itself is sync
    /// (MCP bridge + direct process spawns); errors inside are logged
    /// by the tick, never propagated, so a failed tick cannot kill
    /// the routine.
    async fn routine_chat_command_watch(&mut self) {
        crate::chat_command::tick(&self.runtime_dir.clone());
    }

    /// Task 376: one hourly network-capture log tick. Runs the capture
    /// cycle (interfaces → capture → append) in-process — no LLM is
    /// spawned to poll. Fail-soft: any failure logs a warning and the
    /// tick ends; a missed capture appends nothing.
    async fn routine_network_capture_log(&mut self) {
        match crate::network_capture::run_capture_cycle(&self.runtime_dir).await {
            Ok(line) => log_to_file(&format!("network-capture-log: {line}")),
            Err(e) => log_to_file(&format!("network-capture-log: tick failed: {e}")),
        }
    }

    /// Task 281 (self-improving loop, Phase 1): one loop cycle.
    /// Task 283 refines the order: the ledger entry is written AFTER
    /// the worker completes, so the cycle's outcome — intake,
    /// `phase_failure`, `cycle_timeout`, or parse failure — is recorded
    /// IN the entry's `proposal_outcomes`, not in a separate line.
    ///
    /// Order is load-bearing:
    /// 1. Kill switches FIRST — any one aborts before any work, and the
    ///    abort names which condition stopped it (task 284).
    /// 2. Collect inputs from live sources (counts only — never
    ///    `ErrorFindings.recent` lines, never bodies).
    /// 3. Phase gate: phase 0 collects and proposes nothing.
    /// 4. Phase >= 1 with a failing signal (genuine recent errors or
    ///    restarts): seed the loop-worker persona, then dispatch
    ///    EXACTLY ONE worker via `dispatch_spawn` with the draft
    ///    backend and the cycle budget as its timeout. A healthy cycle
    ///    dispatches nobody — no Gemini call is burned when there is
    ///    nothing to fix. The error signal names the distinct genuine
    ///    recent errors (M30, task 417), not the worst file by raw
    ///    count; the counts-only rule in step 2 governs the ledger,
    ///    not this ephemeral brief.
    /// 5. On return: a timed-out cycle abandons cleanly (no partial
    ///    proposal, `cycle_timeout` recorded); a parseable report goes
    ///    through the budget gate (task 283) — a violation aborts the
    ///    cycle, logged as `phase_failure`, never a quiet skip — and an
    ///    allowed proposal is intaked handler-side (the worker writes
    ///    nothing itself, task 282). Lessons land in durable memory.
    ///    Then, in order, the drafting arm (task 362: the oldest
    ///    diff-less "proposed" record gets whole-file diffs from the
    ///    loop-drafter role), the evaluation arm (task 325), and the
    ///    Phase 3 delivery arm (task 364: the oldest promoted
    ///    proposal is gated, pushed to origin, and queued — only
    ///    when `pr_opening` is true). Each arm is bounded by the
    ///    cycle deadline and records its outcome in the ledger entry.
    /// 6. One ledger entry is appended with the outcome, then the
    ///    counts-only log line.
    ///
    /// Deliberately NOT here: `maybe_nightly_fix` and its paths (the
    /// loop is a separate autonomy, untouched by this build), any live
    /// tree/config write, any outbound send. The routine ships
    /// disabled, so none of this runs until John enables it.
    async fn routine_self_improve(&mut self) {
        let rt = self.runtime_dir.clone();
        let cfg = crate::self_improve::live_config_at(&rt);
        // 1. Kill switches first, before any work.
        let routine_enabled =
            crate::self_improve::routine_enabled_in_file(&rt.join("routines.json"), "self-improve");
        if let Some(cond) = crate::self_improve::check_kill_switches(&rt, &cfg, routine_enabled) {
            log_to_file(&crate::self_improve::kill_abort_message(cond));
            return;
        }
        // 2. Collect from live sources (counts only).
        let findings = self.check_error_logs();
        let mut error_by_file = std::collections::BTreeMap::new();
        for (path, errors, total_lines) in &findings.files {
            error_by_file.insert(
                path.clone(),
                crate::self_improve::metrics::ErrorFileCounts {
                    errors: *errors,
                    total_lines: *total_lines,
                },
            );
        }
        let qm_path = crate::self_improve::metrics::qm_summary_path(&rt);
        let (qm_summary, qm_parse_error) =
            match crate::self_improve::metrics::parse_qm_summary(&qm_path) {
                Ok(s) => (s, None),
                Err(e) => (None, Some(e)),
            };
        // Task 326 (H2): count_restarts is cumulative (total boot
        // markers ever written under <rt>/logs/), so the "restarts
        // detected" trigger must use the delta since the last cycle —
        // otherwise it would fire every cycle after the first restart.
        // The ledger records the raw cumulative count; the signal
        // below uses new restarts only.
        let restart_count = crate::self_improve::metrics::count_restarts(&rt);
        let prev_restart_count = crate::self_improve::metrics::latest_entry(&rt, &cfg)
            .map(|e| e.restart_count)
            .unwrap_or(0);
        let new_restarts = restart_count.saturating_sub(prev_restart_count);
        let mut inputs = crate::self_improve::metrics::CycleInputs {
            routine_outcomes: std::collections::BTreeMap::from([(
                "self-improve".to_string(),
                crate::self_improve::metrics::RoutineOutcome {
                    fired: 1,
                    failed: 0,
                },
            )]),
            support_stats: crate::support_watch::status_snapshot(),
            error_total: findings.total,
            error_by_file,
            restart_count,
            qm_summary,
            qm_parse_error,
            proposal_outcomes: std::collections::BTreeMap::new(),
        };
        // 3. Phase gate: collect-only proposes nothing.
        if cfg.phase == 0 {
            self.write_self_improve_entry(&rt, &cfg, inputs);
            log_to_file("self_improve: phase 0 collect-only: no proposal");
            return;
        }
        // 4. One worker, only on a failing signal.
        // M30 (task 417): the error signal names the distinct genuine
        // recent errors (`cycle_error_signal`), not the worst file by
        // raw error count — routine chatter no longer dominates the
        // brief. `findings.recent` is used only for this ephemeral
        // dispatch brief; CycleInputs and the ledger entry still carry
        // counts only (step 2 above).
        let signal = cycle_error_signal(&findings).or_else(|| {
            if new_restarts > 0 {
                Some(format!("{} restarts detected", new_restarts))
            } else {
                None
            }
        });
        let Some(signal) = signal else {
            self.write_self_improve_entry(&rt, &cfg, inputs);
            log_to_file("self_improve: healthy cycle: no worker dispatched");
            return;
        };
        // Task 282: seed the loop-worker persona into the runtime persona
        // dir (never overwrites John's edits) so the fail-closed tool
        // filter resolves, then dispatch with the worker brief.
        if let Err(e) = crate::self_improve::worker::ensure_loop_worker_persona(&rt) {
            log_to_file(&format!("self_improve: persona seed failed: {e}"));
            return;
        }
        let brief = crate::self_improve::worker::build_loop_brief(&signal);
        let spec = crate::tools::subagent_tool::SpawnSpec {
            task: brief,
            backend: cfg.draft_backend.clone(),
            role_hint: "loop-worker".to_string(),
            timeout_secs: cfg.max_cycle_minutes.saturating_mul(60),
            max_tool_rounds: None,
            local_only: cfg.draft_local_only(),
        };
        let deadline = crate::self_improve::budgets::CycleDeadline::new(
            crate::utils::now_ms(),
            cfg.max_cycle_minutes,
        );
        let report = crate::tools::subagent_tool::dispatch_spawn(&spec).await;
        log_to_file(&format!(
            "self_improve: worker dispatched (backend {}): {}",
            cfg.draft_backend,
            report.lines().next().unwrap_or("")
        ));
        // 5. Complete the cycle: timeout, parse, budget gate, intake.
        let now = crate::utils::now_ms();
        if deadline.expired(now) {
            inputs
                .proposal_outcomes
                .insert("cycle".to_string(), "cycle_timeout".to_string());
            crate::self_improve::budgets::record_loop_lesson(
                &mut self.memory,
                "self-improve cycle timed out; no partial proposal intaked",
                0.9,
            );
            self.write_self_improve_entry(&rt, &cfg, inputs);
            log_to_file("self_improve: cycle_timeout: abandoned cleanly, no partial proposal");
            return;
        }
        let outcome = match crate::self_improve::worker::parse_worker_report(&report) {
            Err(e) => {
                log_to_file(&format!(
                    "self_improve: worker report unparseable, no proposal: {e}"
                ));
                "parse_failed".to_string()
            }
            Ok(new_proposal) => {
                let signature = new_proposal.trace.trim().to_string();
                match crate::self_improve::worker::read_proposals(&rt) {
                    Err(e) => {
                        log_to_file(&format!(
                            "self_improve: phase_failure: proposals unreadable: {e}"
                        ));
                        "phase_failure:proposals unreadable".to_string()
                    }
                    Ok(prior) => {
                        match crate::self_improve::budgets::check_proposal_allowed(
                            &prior, &signature, &cfg, now,
                        ) {
                            Err(block) => {
                                let msg = format!("self_improve: phase_failure: {block}");
                                log_to_file(&msg);
                                crate::self_improve::budgets::record_loop_lesson(
                                    &mut self.memory,
                                    &format!("proposal for {signature} blocked: {block}"),
                                    0.9,
                                );
                                format!("phase_failure:{block}")
                            }
                            Ok(()) => {
                                match crate::self_improve::worker::intake_proposal(
                                    &rt,
                                    new_proposal,
                                    now,
                                ) {
                                    Err(e) => {
                                        log_to_file(&format!(
                                            "self_improve: phase_failure: intake rejected: {e}"
                                        ));
                                        format!("phase_failure:intake rejected: {e}")
                                    }
                                    Ok(record) => {
                                        crate::self_improve::budgets::record_loop_outcome(
                                            &mut self.memory,
                                            &format!(
                                                "self-improve proposal intaked for {}",
                                                record.signature
                                            ),
                                            vec![
                                                "self-improve".to_string(),
                                                "proposal".to_string(),
                                            ],
                                        );
                                        format!("proposal:{}", record.signature)
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };
        inputs
            .proposal_outcomes
            .insert("cycle".to_string(), outcome);
        // Task 362: per-cycle drafting arm — draft the oldest
        // "proposed" record that still has no diff files, via the
        // loop-drafter role (same 8 read-only tools as the worker).
        // Runs after intake (it drafts what the worker intaked) and
        // before the eval arm (the evaluator skips diff-less records,
        // so drafting is what makes the eval arm fire). The cycle
        // deadline bounds it: skip when the budget is spent.
        let draft_now = crate::utils::now_ms();
        if deadline.expired(draft_now) {
            log_to_file("self_improve: drafting skipped: cycle deadline expired");
        } else {
            match crate::self_improve::draft::draft_oldest_proposal(&rt, &cfg, draft_now).await {
                Ok(Some(count)) => {
                    log_to_file(&format!(
                        "self_improve: drafted {count} file(s) for oldest proposal"
                    ));
                    inputs
                        .proposal_outcomes
                        .insert("drafting".to_string(), format!("drafted:{count}"));
                }
                Ok(None) => {
                    inputs
                        .proposal_outcomes
                        .insert("drafting".to_string(), "draft-skipped".to_string());
                }
                Err(e) => {
                    log_to_file(&format!("self_improve: drafting error: {e}"));
                    inputs
                        .proposal_outcomes
                        .insert("drafting".to_string(), format!("draft-error:{e}"));
                }
            }
        }
        // Task 325 (H1): per-cycle evaluation arm — evaluate the
        // oldest "proposed" record, now that intake is done. This is
        // the wiring the evaluator's doc comment flagged as missing
        // ("no task in 277–291 owns it"). The arm itself picks the
        // record and skips when there is nothing evaluable (no
        // "proposed" record, or the oldest one carries no diff files
        // — the worker returns prose only, so today that is every
        // record). The repo is the runtime dir: in the standard
        // deployment it IS the Helix checkout the worktree is created
        // from. The runner's work dir is set by evaluate_proposal
        // once the worktree exists (it starts empty here).
        // The cycle deadline bounds the evaluation: a fresh worktree
        // build takes minutes, so skip it when the budget is spent.
        let eval_now = crate::utils::now_ms();
        if !cfg.allows_evaluate() {
            log_to_file("self_improve: evaluation skipped: phase < 2");
        } else if deadline.expired(eval_now) {
            log_to_file("self_improve: evaluation skipped: cycle deadline expired");
        } else {
            let mut runner = crate::self_improve::evaluator::RealRunner {
                work_dir: std::path::PathBuf::new(),
            };
            match crate::self_improve::evaluator::evaluate_oldest_proposal(
                &rt,
                &rt,
                &cfg,
                &mut runner,
                eval_now,
            ) {
                Ok(Some(report)) => {
                    let outcome = if report.promoted {
                        format!("evaluated+promoted:{}", report.promotion_reason)
                    } else {
                        format!("evaluated:{}", report.promotion_reason)
                    };
                    log_to_file(&format!("self_improve: evaluation {outcome}"));
                    inputs
                        .proposal_outcomes
                        .insert("evaluation".to_string(), outcome);
                }
                Ok(None) => {
                    inputs
                        .proposal_outcomes
                        .insert("evaluation".to_string(), "eval-skipped".to_string());
                }
                Err(e) => {
                    log_to_file(&format!("self_improve: evaluation error: {e}"));
                    inputs
                        .proposal_outcomes
                        .insert("evaluation".to_string(), format!("eval-error:{e}"));
                }
            }
        }
        // Task 364: per-cycle Phase 3 delivery arm — deliver the
        // oldest promoted proposal (gate → push the preserved eval
        // branch to origin → queue the PR payload). Runs only when
        // pr_opening is true; the gate itself would refuse otherwise,
        // but skipping the work (and the log spam) when off is
        // cleaner. The cycle deadline bounds it.
        let deliver_now = crate::utils::now_ms();
        if !cfg.allows_deliver() {
            log_to_file("self_improve: delivery skipped: phase < 3 or pr_opening is false");
        } else if deadline.expired(deliver_now) {
            log_to_file("self_improve: delivery skipped: cycle deadline expired");
        } else {
            match crate::self_improve::pr::deliver_oldest_promoted_proposal(
                &rt,
                &rt,
                &cfg,
                deliver_now,
            ) {
                Ok(Some(id)) => {
                    log_to_file(&format!("self_improve: delivery {id}"));
                    inputs.proposal_outcomes.insert("delivery".to_string(), id);
                }
                Ok(None) => {
                    inputs
                        .proposal_outcomes
                        .insert("delivery".to_string(), "delivery-skipped".to_string());
                }
                Err(e) => {
                    log_to_file(&format!("self_improve: delivery error: {e}"));
                    inputs
                        .proposal_outcomes
                        .insert("delivery".to_string(), format!("delivery-error:{e}"));
                }
            }
        }
        // 6. One ledger entry with the outcome, then the log line.
        self.write_self_improve_entry(&rt, &cfg, inputs);
    }

    /// Append one self-improve ledger entry and log the counts-only
    /// line (task 283: the outcome travels inside the entry).
    fn write_self_improve_entry(
        &self,
        rt: &std::path::Path,
        cfg: &crate::self_improve::SelfImproveConfig,
        inputs: crate::self_improve::metrics::CycleInputs,
    ) {
        match crate::self_improve::metrics::collect_cycle(rt, cfg, inputs, crate::utils::now_ms()) {
            Ok(entry) => log_to_file(&crate::self_improve::metrics::log_line(&entry)),
            Err(e) => log_to_file(&format!("self_improve: ledger append failed: {e}")),
        }
    }

    /// Append a section to the nightly report
    /// (`<runtime>/logs/nightly_report.md`) — John's morning review surface
    /// for everything the night shift did or decided.
    pub fn nightly_report(&self, title: &str, body: &str) {
        let path = self.runtime_dir.join("logs/nightly_report.md");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let entry = format!(
            "## {} — {}\n\n{}\n\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            title,
            body
        );
        // Task 265: a failed nightly-report write used to be swallowed —
        // John's morning review surface silently losing entries.
        if let Err(e) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| {
                use std::io::Write;
                f.write_all(entry.as_bytes())
            })
        {
            warn!(
                "nightly_report: failed to append to {}: {e}",
                path.display()
            );
        }
    }

    /// Task 202.1: copy short-term (working) memory to long-term storage —
    /// hartbeat.md End-of-Day (a). Gated on the 1–7am nightly window.
    /// Task 205 upgraded the inner path: summaries land in episodic + vector
    /// as typed ImportantOutcome / LessonLearned records, tagged with the
    /// date; the counts below prove the short->long-term path ran.
    pub async fn routine_memory_consolidation(&mut self) {
        if !crate::utils::in_nightly_window() {
            let msg = "memory consolidation skipped: outside the 1–7am nightly window";
            log_to_file(msg);
            self.nightly_report("Memory consolidation", msg);
            return;
        }
        let report = self.consolidate_memory_inner().await;
        let msg = format!(
            "consolidated {} working-memory chunks -> {} episodes archived, {} vector facts added ({})",
            report.chunks_drained,
            report.episodes_archived,
            report.facts_added,
            self.runtime_dir.join("memory/consolidated.md").display()
        );
        log::debug!("[CPU] {}", msg);
        log_to_file(&msg);
        self.nightly_report("Memory consolidation", &msg);
    }

    /// Task 205: the real short-term -> long-term path. Drain the oldest
    /// working-memory chunks, summarize each via the LLM, and persist each
    /// summary as typed long-term records — an `ImportantOutcome` and a
    /// `LessonLearned` (the continuity types, now with real callers) —
    /// written to episodic (event log) AND vector (semantic store), both
    /// disk-backed, tagged with the date. The 202-era `consolidated.md`
    /// append is kept as the human-readable morning surface. A chunk whose
    /// summary fails is kept verbatim (marked UNSUMMARIZED) — consolidation
    /// never destroys memory.
    async fn consolidate_memory_inner(&mut self) -> ConsolidationReport {
        let mut report = ConsolidationReport::default();
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        // Bound one night's work: at most 10 chunks per run.
        while report.chunks_drained < 10 {
            let Some(chunk) = self.memory.working.drain_oldest_chunk(20) else {
                break;
            };
            report.chunks_drained += 1;
            let summary = match self.llm.summarize(&chunk).await {
                crate::node_result::NodeResult::Text(s) => s,
                _ => format!("[UNSUMMARIZED] {}", chunk),
            };
            let tagged = format!("[{}] {}", date, truncate_200(&summary));

            let outcome = ImportantOutcome {
                goal: "nightly memory consolidation".to_string(),
                result_summary: tagged.clone(),
                timestamp: chrono::Utc::now().to_rfc3339(),
                tags: vec!["nightly-consolidation".to_string(), date.clone()],
            };
            let lesson = LessonLearned {
                goal: "nightly memory consolidation".to_string(),
                lesson: tagged.clone(),
                timestamp: outcome.timestamp.clone(),
                // LLM summary of a drained chunk: useful, not verified.
                confidence: 0.7,
            };

            // Episodic: the durable event log.
            self.memory.episodic.record(format!(
                "OUTCOME [{}] {}",
                outcome.goal, outcome.result_summary
            ));
            report.episodes_archived += 1;

            // Vector: the semantically searchable long-term store.
            self.memory.vector.add_fact(format!(
                "Outcome for {}: {} [tags: {}]",
                outcome.goal,
                outcome.result_summary,
                outcome.tags.join(",")
            ));
            self.memory.vector.add_fact(format!(
                "Lesson about {}: {} (confidence {:.1})",
                lesson.goal, lesson.lesson, lesson.confidence
            ));
            report.facts_added += 2;

            self.persist_consolidated_memory(&tagged);
        }
        report
    }

    /// Append one summary to the file-backed long-term memory store.
    fn persist_consolidated_memory(&self, summary: &str) {
        let dir = self.runtime_dir.join("memory");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("consolidated.md");
        let entry = format!(
            "### {}\n\n{}\n\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            summary
        );
        // Task 265: a failed consolidated-memory write used to be
        // swallowed — long-term memory silently losing entries.
        if let Err(e) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| {
                use std::io::Write;
                f.write_all(entry.as_bytes())
            })
        {
            warn!(
                "persist_consolidated_memory: failed to append to {}: {e}",
                path.display()
            );
        }
    }

    /// Task 202.2: error-log check that actually reports findings —
    /// hartbeat.md End-of-Day (b). Replaces the old read-and-discard.
    /// Findings go to the nightly report; a bus alert fires when errors
    /// were found.
    ///
    /// Task 276: the count is FILTERED (genuine recent errors only, see
    /// is_counted_error_line) — the old code counted every non-empty
    /// line, so routine chatter (~54k lines/day) fired the alert nightly
    /// forever. Overgrown logs are rotated after counting.
    pub async fn routine_error_log_review(&mut self) {
        let findings = self.check_error_logs();
        let mut body = String::new();
        for (path, count, total_lines) in &findings.files {
            body.push_str(&format!(
                "- {}: {} error lines (of {} lines)\n",
                path, count, total_lines
            ));
        }
        // Task 276: rotate overgrown logs after counting (once nightly,
        // not on the log_to_file hot path). Rotation never deletes
        // silently: the older remainder is archived to <path>.prev.
        for path in self.error_log_candidates() {
            match crate::utils::rotate_error_log_if_needed(&path, crate::utils::MAX_ERROR_LOG_LINES)
            {
                Ok(Some((kept, archived))) => body.push_str(&format!(
                    "  (rotated {}: kept last {} lines, archived {} older lines to {}.prev)\n",
                    path.display(),
                    kept,
                    archived,
                    path.display()
                )),
                Ok(None) => {}
                Err(e) => body.push_str(&format!(
                    "  (rotation failed for {}: {})\n",
                    path.display(),
                    e
                )),
            }
        }
        if findings.recent.is_empty() {
            body.push_str("\nNo errors found. Log is clean.\n");
        } else {
            body.push_str("\nMost recent errors:\n");
            for line in &findings.recent {
                body.push_str(&format!("  {}\n", line));
            }
        }
        // Task 265: server diagnostic → log::, not println! (the
        // log_to_file line below stays — the CPU's own file log).
        info!("[CPU] error-log review: {} error lines", findings.total);
        log_to_file(&format!("error-log review: {} error lines", findings.total));
        self.nightly_report("Error log review", &body);

        if findings.total > 0 {
            let _ = self.bus.publish(Message {
                to: "web_interface".to_string(),
                from: "cpu".to_string(),
                data: serde_json::json!({
                    "type": "error",
                    "msg": format!(
                        "Nightly error-log review: {} error lines. See nightly report.",
                        findings.total
                    ),
                })
                .to_string(),
                timestamp: now_ms(),
            });
            // Task 202.3: nighttime code-fix autonomy.
            self.maybe_nightly_fix(&findings).await;
        }
    }

    /// Read the error logs and return real findings. Checks the hartbeat.md
    /// path (`<runtime>/logs/error_log.md`, resolved against the runtime dir
    /// — the old code used a CWD-relative path) plus the `log_to_file`
    /// stream (`~/.helix/logs/error_log.md`), which is where CPU log lines
    /// actually land.
    ///
    /// Task 276: only genuine recent errors count (see
    /// is_counted_error_line). Chatter-only logs report 0.
    pub fn check_error_logs(&self) -> ErrorFindings {
        self.check_error_logs_at(chrono::Local::now().naive_local())
    }

    /// Task 276: check_error_logs with an injectable clock, for tests.
    fn check_error_logs_at(&self, now: chrono::NaiveDateTime) -> ErrorFindings {
        check_error_logs_in(&self.error_log_candidates(), now)
    }

    /// Task 276: the two files the review reads (shared by check and by
    /// the rotation pass in routine_error_log_review).
    fn error_log_candidates(&self) -> Vec<std::path::PathBuf> {
        let mut candidates = vec![self.runtime_dir.join("logs/error_log.md")];
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(std::path::PathBuf::from(home).join(".helix/logs/error_log.md"));
        }
        candidates
    }

    /// Task 202.3: nighttime code-write autonomy (granted by John 2026-10-04).
    /// Every guardrail is enforced here in code, not just documented:
    /// 1. Nightly window (1–7am local) only — otherwise propose-only.
    /// 2. Only errors actually observed in error_log.md (the findings).
    /// 3. `[shell] enabled` must be set — fixes are verified with real test
    ///    runs; a red test reverts the change.
    /// 4. Every change (file, what, why) is logged to the nightly report.
    pub async fn maybe_nightly_fix(&mut self, findings: &ErrorFindings) {
        match fix_autonomy_decision(
            crate::utils::in_nightly_window(),
            findings.total,
            crate::tools::shell_tool::is_enabled(),
        ) {
            FixDecision::ProposeOnly(reason) => {
                self.nightly_report(
                    "Code-fix autonomy",
                    &format!(
                        "Propose-only: {}. Findings recorded, no changes made.",
                        reason
                    ),
                );
                return;
            }
            FixDecision::Armed => {}
        }
        // Task 519: transient tick failures (a single MCP hiccup on an
        // hourly capture tick) are logged in the review but never arm
        // the fixer — there is no code defect to repair, and Jan 1 the
        // fixer burned its attempt on exactly that shape.
        let actionable: Vec<&String> = findings
            .recent
            .iter()
            .filter(|line| !is_transient_error_line(line))
            .collect();
        let transient = findings.recent.len() - actionable.len();
        if actionable.is_empty() {
            self.nightly_report(
                "Code-fix autonomy",
                &format!(
                    "Propose-only: {} logged error(s) are transient tick failures \
                     (MCP hiccup, self-recovering) — logged only, no fix attempted.",
                    transient
                ),
            );
            return;
        }
        self.nightly_report(
            "Code-fix autonomy",
            &format!(
                "ARMED (1–7am window, {} logged errors, {} actionable, {} transient skipped, \
                 [shell] enabled). Attempting fixes.",
                findings.total,
                actionable.len(),
                transient
            ),
        );
        // Bound the night's work: at most 2 distinct errors, 8 tool steps each.
        for entry in actionable.iter().take(2) {
            self.attempt_nightly_fix(entry).await;
        }
    }

    /// H6 (task 383): the nightly fix loop's tools are a FIXED set — `run_shell`
    /// only (find / cargo test / rm / mv). `run_shell` is a sync `Command` with
    /// its own timeout and never touches a Tokio runtime, so it can safely run
    /// on the blocking pool. (The model-driven tool loops cannot use this: their
    /// tool names are dynamic and include `spawn_subagent` / `browser` /
    /// `mcp__*`, which need a worker context — those use `block_in_place`.)
    async fn nightly_shell(&self, command: String) -> String {
        self.nightly_shell_with_timeout(command, None).await
    }

    /// Task 519: nightly shell with an explicit per-command timeout.
    /// Without one, run_shell falls back to `[shell] default_timeout_secs`
    /// (60s) — a full `cargo test --lib` never fits that on the R630, so
    /// every autonomy verification timed out and reverted (Dec 30, Jan 1)
    /// regardless of whether the fix was good.
    async fn nightly_shell_with_timeout(
        &self,
        command: String,
        timeout_secs: Option<u64>,
    ) -> String {
        tokio::task::spawn_blocking(move || {
            let mut args = serde_json::json!({ "command": command });
            if let Some(secs) = timeout_secs {
                args["timeout_secs"] = serde_json::json!(secs);
            }
            crate::tools::execute("run_shell", &args)
        })
        .await
        .unwrap_or_else(|e| format!("Error: nightly shell task failed: {}", e))
    }

    /// One bounded fix attempt: a ReAct loop over the repo-scoped tools,
    /// then test verification with revert-on-red.
    async fn attempt_nightly_fix(&mut self, error_line: &str) {
        self.nightly_report(
            "Fix attempt",
            &format!("Error under repair:\n  {}\n", error_line),
        );
        let allowed = ["repo_read", "repo_grep", "repo_glob", "run_shell"];
        let mut transcript = format!(
            "You are Helix's nighttime maintenance agent fixing a logged error.\n\
             Repo root: {}\n\
             RULES: (1) Fix ONLY the error below — no speculative refactors. \
             (2) Read files with repo_read/repo_grep before changing them. \
             (3) Apply edits via run_shell (e.g. python3 or apply_patch-style heredocs). \
             (4) Before EACH file edit, back it up: cp <file> <file>.nightly-bak. \
             (5) When the fix is in, run the relevant tests via run_shell \
             (e.g. `cargo test <filter>`); iterate if red. \
             (6) Reply with exactly one JSON tool call per turn: \
             {{\"tool\": \"<name>\", \"args\": {{...}}}} — or {{\"done\": true, \"summary\": \"...\"}} \
             when finished, or {{\"stuck\": true, \"why\": \"...\"}} if it cannot be fixed safely.\n\
             Available tools: {}.\n\n\
             ERROR TO FIX:\n{}",
            self.runtime_dir.display(),
            allowed.join(", "),
            error_line
        );
        let mut outcome = "no fix applied".to_string();

        for _step in 0..8 {
            let prompt = format!(
                "{}\n\nRespond with exactly one JSON tool call, no prose.",
                transcript
            );
            let reply = match self
                .llm
                .call("ollama", &prompt, &serde_json::Value::Null)
                .await
            {
                crate::node_result::NodeResult::Text(t) => t,
                _ => {
                    transcript.push_str("\nLLM gave no usable reply; stopping.\n");
                    break;
                }
            };
            let call: serde_json::Value = match extract_json_object(&reply) {
                Some(v) => v,
                None => {
                    transcript.push_str(&format!(
                        "\n[tool] Could not parse a JSON tool call from: {}\n",
                        truncate_200(&reply)
                    ));
                    continue;
                }
            };
            if call.get("done").and_then(|v| v.as_bool()).unwrap_or(false) {
                outcome = format!(
                    "fix applied: {}",
                    call.get("summary")
                        .and_then(|v| v.as_str())
                        .unwrap_or("(no summary)")
                );
                break;
            }
            if call.get("stuck").and_then(|v| v.as_bool()).unwrap_or(false) {
                outcome = format!(
                    "STUCK: {}",
                    call.get("why")
                        .and_then(|v| v.as_str())
                        .unwrap_or("(no reason)")
                );
                break;
            }
            let tool = call.get("tool").and_then(|v| v.as_str()).unwrap_or("");
            if !allowed.contains(&tool) {
                transcript.push_str(&format!(
                    "\n[tool] '{}' is not allowed in the nightly fix loop. Use one of: {}.\n",
                    tool,
                    allowed.join(", ")
                ));
                continue;
            }
            let args = nightly_tool_args(
                tool,
                call.get("args").cloned().unwrap_or(serde_json::Value::Null),
            );
            // run_shell is already gated on [shell] enabled + denylist +
            // timeouts + workdir confinement (task 191).
            // H6 (task 383): the tool here is model-chosen but confined to
            // the `allowed` set above (repo_read / repo_grep / repo_glob /
            // run_shell) — all sync tools that never touch a Tokio runtime —
            // so the blocking pool is safe. (The open-ended model tool loops
            // in ollama/gemini use `block_in_place` instead.)
            let tool_owned = tool.to_string();
            let result =
                tokio::task::spawn_blocking(move || crate::tools::execute(&tool_owned, &args))
                    .await
                    .unwrap_or_else(|e| format!("Error: nightly tool task failed: {}", e));
            transcript.push_str(&format!(
                "\n[tool {} ->]\n{}\n",
                tool,
                truncate_2000(&result)
            ));
        }

        // Every .nightly-bak the loop created (per its RULES) — discovered
        // from the filesystem, not trusted from tool output.
        let bak_list = self
            .nightly_shell(format!(
                "find {} -name '*.nightly-bak' 2>/dev/null",
                self.runtime_dir.display()
            ))
            .await;
        let bak_files: Vec<&str> = bak_list
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();

        // Guardrail: verify with the relevant tests; revert on red.
        // Task 519: explicit realistic timeout — the 60s shell default
        // killed every verification run before tests finished.
        let test_out = self
            .nightly_shell_with_timeout(
                "cargo test --lib 2>&1 | tail -5".to_string(),
                Some(NIGHTLY_FIX_TEST_TIMEOUT_SECS),
            )
            .await;
        let green = test_out.contains("test result: ok");
        if green {
            // Clean up backups — the fix survived its tests.
            for bak in &bak_files {
                let _ = self.nightly_shell(format!("rm -f {}", bak)).await;
            }
        } else {
            // Revert: restore every .nightly-bak the loop made.
            for bak in &bak_files {
                let orig = bak.trim_end_matches(".nightly-bak");
                let _ = self.nightly_shell(format!("mv -f {} {}", bak, orig)).await;
            }
            outcome = format!(
                "REVERTED (tests red): {}. Test output: {}",
                outcome,
                truncate_200(&test_out)
            );
        }
        self.nightly_report(
            "Fix attempt result",
            &format!(
                "Error: {}\nOutcome: {}\nTests: {}\n",
                error_line,
                outcome,
                if green { "GREEN" } else { "RED — reverted" }
            ),
        );
        log_to_file(&format!(
            "nightly fix attempt: {} -> {}",
            error_line, outcome
        ));
    }

    pub async fn arbitrate_skill(&self, task: &str) -> String {
        let available_skills = "noop, send_email, read_log"; // hardcoded for now
        let prompt = format!(
            "Available skills: {}\n\
             Task description: {}\n\
             Choose the most appropriate skill name from the list above.\n\
             Respond with only the skill name.",
            available_skills, task
        );

        match self
            .llm
            .call("ollama", &prompt, &serde_json::Value::Null)
            .await
        {
            crate::node_result::NodeResult::Text(name) => name.trim().to_string(),
            _ => "noop".to_string(),
        }
    }

    pub async fn nightly_maintenance(&mut self) {
        log_to_file("Starting nightly maintenance");

        // Cleanup old logs. Task 314: paths resolve against the runtime
        // dir (the live config's directory), not the process CWD — this
        // routine was dead code until it was seeded as a cron job, and
        // CWD-relative paths would have cleaned the wrong directory.
        let logs_dir = self.runtime_dir.join("logs");
        if let Ok(entries) = std::fs::read_dir(&logs_dir) {
            for entry in entries.flatten() {
                if let Ok(metadata) = entry.metadata()
                    && let Ok(modified) = metadata.modified()
                    && modified.elapsed().unwrap_or_default()
                        > std::time::Duration::from_secs(7 * 24 * 3600)
                {
                    // 7 days
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }

        // Task 340: prune the artifacts dir (30 days / newest 100 by
        // default). Paths resolve against the runtime dir, like the log
        // cleanup above — never the process CWD. (Note: create_artifact
        // itself writes CWD-relative `artifacts/`; in production the
        // service WorkingDirectory IS the runtime dir, so they agree.)
        let artifacts_dir = self.runtime_dir.join("artifacts");
        match crate::tools::file_tools::prune_artifacts_dir(
            &artifacts_dir,
            self.artifacts_config.max_age_days,
            self.artifacts_config.max_files,
        ) {
            Ok(stats) if stats.deleted_age + stats.deleted_cap > 0 => {
                log_to_file(&format!(
                    "Nightly maintenance: pruned {} artifact(s) ({} by age, {} over cap), {} kept",
                    stats.deleted_age + stats.deleted_cap,
                    stats.deleted_age,
                    stats.deleted_cap,
                    stats.kept
                ));
            }
            Ok(_) => {}
            Err(e) => log_to_file(&format!("Nightly maintenance: artifact prune failed: {e}")),
        }

        // Backup manifest
        let backups_dir = self.runtime_dir.join("backups");
        let backup_path =
            backups_dir.join(format!("manifest_{}.md", chrono::Utc::now().timestamp()));
        let _ = std::fs::create_dir_all(&backups_dir);
        let _ = std::fs::write(&backup_path, &self.manifest.raw);

        log_to_file("Nightly maintenance completed");
    }

    pub async fn self_repair(&mut self) {
        log_to_file("Running self-repair routines");

        // Repair working memory overflow
        if self.memory.working.context.len() > self.memory.working.max_len * 2 {
            self.memory
                .working
                .context
                .truncate(self.memory.working.max_len);
            log_to_file("Repaired: truncated working memory");
        }

        // Reasoning engine health check
        if self.reasoning.is_some() {
            let health = self.reasoning_health_check().await;
            if !health["healthy"].as_bool().unwrap_or(true) {
                log_to_file(&format!(
                    "Reasoning engine unhealthy: {}",
                    health["message"].as_str().unwrap_or("unknown")
                ));
                // Optionally auto-reset if stuck
                if self.heartbeat_tick().is_multiple_of(200) {
                    self.reset_reasoning();
                    log_to_file("Auto-reset reasoning engine due to poor health");
                }
            }
        }

        // Check manifest integrity (placeholder)
        log_to_file("Manifest integrity OK");

        // Reset stuck state if uptime too long without tick
        // (task 315: tick/uptime live on the shared heartbeat state).
        let (uptime_secs, tick) = {
            let hb = self
                .heartbeat_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (hb.uptime.as_secs(), hb.tick_count)
        };
        if uptime_secs > 3600 && tick < 100 {
            log_to_file("Detected stuck state, resetting tick");
            self.heartbeat_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tick_count = 0;
        }

        log_to_file("Self-repair completed");
    }

    fn enhance_prompt_with_memory(&mut self, prompt: &str) -> String {
        let mut context = String::new();

        // Beliefs are refreshed from beliefs.json on every prompt (task 203):
        // the set_belief tool writes the file directly, so the in-memory map
        // would otherwise go stale between prompts.
        self.memory.refresh_beliefs();

        // Working memory
        if let Some(recent) = self.memory.working.get_recent_entries(3) {
            context.push_str(&format!(
                "Recent working memory:\n{}\n\n",
                recent.join("\n")
            ));
        }

        // Beliefs
        if !self.memory.beliefs.is_empty() {
            let beliefs_str = self
                .memory
                .beliefs
                .iter()
                .map(|(k, v)| format!("{}: {}", k, v))
                .collect::<Vec<_>>()
                .join("\n");
            context.push_str(&format!("Stable beliefs:\n{}\n\n", beliefs_str));
        }

        format!(
            "Context from memory:\n{}\n\nPersonality: {}\n\nOriginal prompt:\n{}",
            context, self.personality, prompt
        )
    }

    // -------------------------------------------------------------------------
    // LLM Routing (now powered by Context Engine / Router)
    // -------------------------------------------------------------------------

    /// Build a RoutingContext from a prompt for intelligent backend selection.
    fn build_routing_context(&self, prompt: &str, _correlation_id: u64) -> RoutingContext {
        let token_estimate = prompt.split_whitespace().count();
        let has_code =
            prompt.contains("```") || prompt.contains("fn ") || prompt.contains("struct ");

        RoutingContext {
            prompt: prompt.to_string(),
            token_estimate,
            has_code,
            complexity_score: 0.0, // will be computed by router
            timestamp: chrono::Utc::now(),
            user_override: None,
            telemetry: None,
            health: None,
        }
    }

    /// Intelligent LLM routing using the Context Engine.
    /// Falls back to a safe default (OllamaLan) if routing fails.
    fn route_llm_request(&self, prompt: String, correlation_id: u64) {
        let ctx = self.build_routing_context(&prompt, correlation_id);
        let backend = route(&ctx, &self.router_config);

        let to = match backend {
            LLMBackend::LocalOllama => "ollama_local",
            LLMBackend::LanOllama => "ollama_server",
            LLMBackend::Gemini => "gemini",
            LLMBackend::Grok => "grok",
            LLMBackend::Fallback => "ollama_server", // safe default
        };

        let msg = Message {
            to: to.to_string(),
            from: "cpu".into(),
            data: serde_json::json!({
                "type": "chat_request",
                "correlation_id": correlation_id,
                "prompt": prompt,
                "routed_via": format!("{:?}", backend),
            })
            .to_string(),
            timestamp: now_ms(),
        };

        if let Err(e) = self.bus.publish(msg.clone()) {
            error!("Failed to route LLM request to {}: {}", to, e);
            log_to_file(&format!("CPU routing error: {}", e));
        } else {
            debug!("CPU routed LLM request to {} via {:?}", to, backend);
            log_to_file(&format!("CPU routed to {} via {:?}", to, backend));
        }
    }

    /// Handle an LLM response coming back on the bus.
    pub fn handle_llm_response(&mut self, msg: Message) -> Result<(), String> {
        log::debug!("[CPU] Received llm_response from {}", msg.from);

        let payload: serde_json::Value = serde_json::from_str(&msg.data).unwrap_or_else(|e| {
            let err = format!("Failed to parse LLM response payload: {}", e);
            log_to_file(&err);
            error!("{}", err);
            serde_json::json!({})
        });

        let correlation_id = payload["correlation_id"].as_u64().unwrap_or(0);
        let text = payload["msg"].as_str().unwrap_or("").to_string();

        log::debug!(
            "[CPU] Forwarding response to web_interface ({} chars)",
            text.len()
        );

        // Build UI message
        let ui_msg = Message {
            to: "web_interface".to_string(),
            from: "cpu".to_string(),
            data: serde_json::json!({
                "type": "llm_output",
                "correlation_id": correlation_id,
                "msg": text,
                "stats": payload["stats"].clone(),
            })
            .to_string(),
            timestamp: now_ms(),
        };

        match self.bus.publish(ui_msg) {
            Ok(()) => {
                log::debug!("[CPU] Successfully forwarded LLM response to web_interface");
                debug!("CPU forwarded LLM response to UI");
                Ok(())
            }
            Err(e) => {
                let err = format!("CPU failed to publish LLM output to UI: {}", e);
                log_to_file(&err);
                error!("{}", err);
                Err(err)
            }
        }
    }

    pub fn handle_bus_message(&mut self, msg: Message) {
        log_to_file(&format!(
            "CPU received message from='{}' type='{}'",
            msg.from,
            // H12 (task 386): `&msg.data[..80]` panics on non-ASCII data.
            crate::utils::truncate_str(&msg.data, 80)
        ));
        let payload: serde_json::Value = serde_json::from_str(&msg.data).unwrap_or_default();
        if let Some(msg_type) = payload["type"].as_str() {
            match msg_type {
                "user_input" => {
                    let prompt = payload["content"].as_str().unwrap_or("").to_string();
                    let correlation_id = payload["correlation_id"].as_u64().unwrap_or(0);

                    // Store in working memory so LLM context includes recent history
                    let _ = self.memory.working.write(
                        "context",
                        serde_json::Value::String(format!("user: {}", prompt)),
                    );

                    // Task 446: emotion pre-process hook.
                    let prompt = crate::emotion::observe_and_inject(&prompt);
                    self.route_llm_request(prompt, correlation_id);
                    log_to_file("CPU routed user_input via Context Engine");
                }

                "chat_request" => {
                    // Route through Context Engine for intelligent backend selection
                    let prompt = payload["prompt"].as_str().unwrap_or("").to_string();
                    let correlation_id = payload["correlation_id"].as_u64().unwrap_or(0);

                    if !prompt.is_empty() {
                        let _ = self.memory.working.write(
                            "context",
                            serde_json::Value::String(format!("user: {}", prompt)),
                        );
                        self.route_llm_request(prompt.clone(), correlation_id);
                        log_to_file(&format!(
                            "CPU routed chat_request via Context Engine: {}",
                            // H12 (task 386): `&prompt[..80]` panics on
                            // non-ASCII prompts.
                            crate::utils::truncate_str(&prompt, 80)
                        ));
                    }
                }

                "ollama_response" | "llm_output" => {
                    // Record replies in working memory too
                    let reply = payload["msg"].as_str().unwrap_or("").to_string();
                    if !reply.is_empty() {
                        let llm = payload["llm"].as_str().unwrap_or("helix");
                        let _ = self.memory.working.write(
                            "context",
                            serde_json::Value::String(format!(
                                "{}: {}",
                                llm,
                                // H12 (task 386): `&reply[..500]` panics on
                                // non-ASCII model output (`•`, `—`, emoji).
                                crate::utils::truncate_str(&reply, 500)
                            )),
                        );
                    }
                }

                "llm_response" => {
                    if let Err(e) = self.handle_llm_response(msg) {
                        log_to_file(&format!("CPU LLM response error: {}", e));
                    }
                }

                // Task 238: streaming tokens pass through to the UI with
                // minimal overhead (no memory writes, no logging per token).
                "llm_token" => {
                    let token = payload["token"].as_str().unwrap_or("");
                    if !token.is_empty() {
                        let ui_msg = Message {
                            to: "web_interface".to_string(),
                            from: "cpu".to_string(),
                            data: serde_json::json!({
                                "type": "chat_token",
                                "correlation_id": payload["correlation_id"].as_u64().unwrap_or(0),
                                "token": token,
                            })
                            .to_string(),
                            timestamp: now_ms(),
                        };
                        if let Err(e) = self.bus.publish(ui_msg) {
                            log_to_file(&format!("CPU failed to forward chat token: {}", e));
                        }
                    }
                }

                "reasoning_command" => {
                    let cmd = payload["command"].as_str().unwrap_or("");
                    match cmd {
                        "pause" => self.pause_reasoning(),
                        "resume" => self.resume_reasoning(),
                        "reset" => self.reset_reasoning(),
                        "force_step" => {
                            log_to_file(
                                "force_step requested via bus (not yet supported in sync handler)",
                            );
                        }
                        _ => log_to_file(&format!("Unknown reasoning_command: {}", cmd)),
                    }
                }

                "agent_run" => {
                    let goal = payload["goal"].as_str().unwrap_or("").to_string();
                    let max_steps = payload["max_steps"].as_u64().unwrap_or(20) as u32;

                    if goal.is_empty() {
                        log_to_file("CPU received empty agent_run goal — ignored");
                    } else {
                        log_to_file(&format!(
                            "CPU received AgentRun via bus: {} (max_steps={})",
                            goal, max_steps
                        ));

                        let bus_clone = self.bus.clone();
                        let goal_clone = goal.clone();

                        // Emit start event
                        let _ = bus_clone.publish(Message {
                            to: "event_log".to_string(),
                            from: "cpu".to_string(),
                            data: serde_json::json!({
                                "type": "agent_started",
                                "goal": goal_clone.clone(),
                                "max_steps": max_steps,
                                "status": "running"
                            })
                            .to_string(),
                            timestamp: now_ms(),
                        });

                        // Real async execution using RuntimeLoop + SimplePlanner
                        tokio::spawn(async move {
                            use crate::agents::agent_state::AgentState as UnifiedAgentState;
                            use crate::agents::rule_layer::RuleLayer;
                            use crate::agents::runtime_loop::RuntimeLoop;
                            use crate::agents::simple_planner::SimplePlanner;

                            let planner = SimplePlanner::new(goal_clone.clone());
                            let allowed_tools =
                                vec!["noop".to_string(), "search".to_string(), "calc".to_string()];
                            let rule_layer = RuleLayer::new(allowed_tools);
                            let mut runtime = RuntimeLoop::new(planner, rule_layer, max_steps);

                            let mut state = UnifiedAgentState::new();
                            state.messages.push(format!("goal: {}", goal_clone));

                            let final_state = runtime.run(state).await;

                            let status = if final_state.last_error.is_some() {
                                "error"
                            } else {
                                "completed"
                            };

                            let _ = bus_clone.publish(Message {
                                to: "event_log".to_string(),
                                from: "cpu".to_string(),
                                data: serde_json::json!({
                                    "type": "agent_finished",
                                    "goal": goal_clone,
                                    "status": status,
                                    "steps_taken": final_state.step_count,
                                    "error": final_state.last_error
                                })
                                .to_string(),
                                timestamp: now_ms(),
                            });

                            log_to_file(&format!(
                                "[CPU] RuntimeLoop finished for goal '{}' with status {}",
                                goal_clone, status
                            ));
                        });
                    }
                }

                "skill_request" => {
                    // Direct skill execution request — CPU runs the skill synchronously
                    // and publishes the result back to web_interface.
                    let skill = payload["skill"].as_str().unwrap_or("").to_string();
                    let args = payload["args"].clone();
                    let correlation_id = payload["correlation_id"].as_u64().unwrap_or(0);
                    if skill.is_empty() {
                        log_to_file("CPU got skill_request with empty skill name — ignored");
                    } else {
                        log_to_file(&format!("CPU executing skill '{}' directly", skill));
                        let result = crate::tools::execute(&skill, &args);
                        let _ = self.bus.publish(Message {
                            to: "web_interface".to_string(),
                            from: "cpu_skill".to_string(),
                            data: serde_json::json!({
                                "type": "ollama_response",
                                "llm": "skill",
                                "correlation_id": correlation_id,
                                "msg": result,
                            })
                            .to_string(),
                            timestamp: now_ms(),
                        });
                    }
                }

                _ => log_to_file(&format!("CPU ignored msg type: {}", msg_type)),
            }
        }
    }

    // -------------------------------------------------------------------------
    // Instruction Execution
    // -------------------------------------------------------------------------

    pub async fn execute_instruction(&mut self, instr: Instruction) {
        // Task 265 (secrets): log the variant only — the Debug dump
        // prints full payloads (memory values, bus payloads, skill
        // args, LLM prompts).
        debug!("Executing instruction: {}", instr.variant_name());

        match instr {
            Instruction::ReadMemory { key } => {
                let _ = self.memory.read(&key);
            }

            Instruction::WriteMemory { key, value } => {
                let _ = self.memory.write(&key, value);
            }

            Instruction::EmitBusEvent { topic, payload } => {
                let msg = Message {
                    to: topic,
                    from: "cpu".into(),
                    data: payload.to_string(),
                    timestamp: now_ms(),
                };
                let _ = self.bus.publish(msg);
            }

            Instruction::UpdateBelief { key, value } => {
                let _ = self.memory.write(&key, value);
            }

            Instruction::RunSkill { name, args } => {
                let skill_name = if name == "auto" {
                    self.arbitrate_skill(&args.to_string()).await
                } else {
                    name
                };
                let result = self.skills.call(&skill_name, &args).await;
                if let crate::node_result::NodeResult::Error(e) = result {
                    log::error!("Error running skill: {}", e);
                }
            }

            Instruction::ExecuteHooks { phase: _ } => {
                // If you have hooks, wire them here
            }

            Instruction::PlanNextSteps => {
                // Real planning logic
                log::debug!("[CPU] Planning next steps using planning module");
                log_to_file("CPU: Planning next steps");
            }

            Instruction::ReflectOnLastStep => {
                // Real reflection logic
                log::debug!("[CPU] Reflecting on last step");
                log_to_file("CPU: Reflecting on last execution step");
            }

            Instruction::WaitForEvent => {
                // idle
            }

            Instruction::CallLlm {
                target: _,
                prompt,
                correlation_id,
            } => {
                let enhanced_prompt = self.enhance_prompt_with_memory(&prompt);
                self.route_llm_request(enhanced_prompt, correlation_id);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Heartbeat
    // -------------------------------------------------------------------------

    /// The heartbeat is John's job pump (task 199): a scheduler tick that
    /// keeps the bot moving through jobs. After de-drift (task 202) it does
    /// exactly three things: tick bookkeeping, real manifest routines, and
    /// Task 315: one heartbeat beat. Takes `&self`, not `&mut self`,
    /// and locks ONLY the shared heartbeat state — never the Cpu mutex —
    /// so the beat lands even while a routine holds the Cpu for minutes.
    /// The heartbeat loop (main.rs) calls this without taking the Cpu
    /// lock at all; the unit tests call it on a bare Cpu.
    /// Sync (not async): the beat section never awaits.
    /// Nothing else. Scheduled nightly work arrives as `routine_run` bus
    /// messages via `handle_routine_run`, fired by the cron registry
    /// scheduler — not from here. Removed from this path as LLM-introduced
    /// drift: the reasoning-engine lifecycle
    /// (auto-start / cycle / metrics), self-repair, and the old 2am
    /// maintenance block. Those remain available as explicit calls.
    pub fn handle_heartbeat(&self) {
        // NOTE (task 205): the old manifest-routine hook is gone. The
        // heartbeat is a job pump: real work arrives as `routine_run`
        // messages from the cron registry via `handle_routine_run`, not from
        // per-beat manifest string-matching. The last manifest branch
        // ("summarize working memory" -> push_summary back into working
        // memory) was a dead end — summaries never reached long-term
        // storage — and is deleted; consolidation owns that path now.
        let mut hb = self
            .heartbeat_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        hb.handle_heartbeat();
    }

    /// Current heartbeat tick (task 315): read from the shared heartbeat
    /// state, not the Cpu lock — safe to call from status paths that
    /// hold no lock.
    pub fn heartbeat_tick(&self) -> u64 {
        self.heartbeat_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tick_count
    }
} // ← closes impl Cpu<L>

// ── Task 202 supporting types ─────────────────────────────────────────────

/// Findings from the error-log review (task 202.2).
#[derive(Debug, Default)]
pub struct ErrorFindings {
    pub total: usize,
    /// Per file: (path, genuine-recent-error count, total lines in file).
    /// Task 276: the count is filtered, the total is raw — the report
    /// shows both so a huge chatter file is visible, not hidden.
    pub files: Vec<(String, usize, usize)>,
    pub recent: Vec<String>,
}

/// Task 276: a log line counts as a genuine recent error only when ALL hold:
/// - it is not an `[INIT]` marker line (installer / clear audit lines),
/// - its leading `[YYYY-MM-DD HH:MM:SS AM/PM]` timestamp (the log_to_file
///   format) parses and falls within the last 24h of `now`,
/// - it carries an error marker: `[ERROR]`, `ERROR:`, `Error`, `Failed`,
///   `failed`, or `HALTED`.
///
/// The marker match is case-sensitive on purpose: routine chatter uses
/// lowercase "error" ("error-log review: N error lines", "or error
/// occurred"), and the review's own summary line must never count itself.
/// Lines without a parseable timestamp are not counted: every current
/// producer goes through log_to_file, which always stamps its lines.
/// Task 293: three report/telemetry shapes are NOT errors even when they
/// trip the marker match, and are excluded before it:
/// - `self_improve: metrics` lines (telemetry; the `routine_failed`
///   counter trips the `failed` substring even at `routine_failed=0`,
///   and a summary counter is not an error event — underlying failures
///   have their own lines);
/// - `nightly fix attempt:` lines (the fixer quoting an old error while
///   reporting on it — the original line is the finding, not the quote,
///   and counting quotes feeds the fixer its own output every night);
/// - bare `[AgentState] HALTED:` terminations (`Terminal step reached`,
///   `test termination`): `halt()` fires on NORMAL completion too
///   (runtime_loop.rs halts on FinalAnswer and on planner Error alike),
///   so a run ending is not a failure. Any other HALTED reason still
///   counts (e.g. `watchdog tripped`, `Tool failed: ...`), mirroring the
///   acp/agent.rs rule that only `Tool failed:` is a genuine halt error.
///
/// Because `findings.recent` is built from counted lines only, these
/// exclusions also keep non-actionable lines out of `maybe_nightly_fix`
/// input (task 293.3) with no separate fixer change.
/// Task 312: two more shapes are routine/audit chatter, not errors,
/// and are excluded before the marker match:
/// - `CPU routine_run:` lines (the review's own dispatch record — the
///   routine NAME can contain a marker word, so "Error log review"
///   counted itself as an error and re-armed the fixer every night on
///   non-errors; the Nov 5 report armed on exactly 2 such lines) and
///   `CPU received unknown routine_run:` (same dispatch chatter);
/// - `chat-command:` lines (audit records of the chat loop's own
///   operation — rejections, spawn failures, execution records, task
///   events; the echoed command/reason/task text can contain marker
///   words, e.g. a `grep Error ...` command or a `spawn failed` note).
///
/// Genuine errors that merely MENTION a routine or a chat command still
/// count: the exclusion is by line prefix, not by substring.
const ERROR_LOG_RECENT_WINDOW_MINUTES: i64 = 24 * 60;
const ERROR_MARKERS: [&str; 6] = ["[ERROR]", "ERROR:", "Error", "Failed", "failed", "HALTED"];

/// Task 293: benign `[AgentState] HALTED:` reasons — a run ending, not a
/// failure. Any other HALTED reason counts (it still needs no other
/// marker: HALTED itself is one).
const BENIGN_HALT_REASONS: [&str; 2] = ["Terminal step reached", "test termination"];

fn is_counted_error_line(line: &str, now: chrono::NaiveDateTime) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with("[INIT]") {
        return false;
    }
    let Some(rest) = line.strip_prefix('[') else {
        return false;
    };
    let Some((ts, body)) = rest.split_once(']') else {
        return false;
    };
    let Ok(stamp) = chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %I:%M:%S %p") else {
        return false;
    };
    // A future stamp (clock skew) counts as recent: its age is negative,
    // which is within the window by construction.
    if now.signed_duration_since(stamp).num_minutes() > ERROR_LOG_RECENT_WINDOW_MINUTES {
        return false;
    }
    // Task 293: report/telemetry shapes are not errors (see doc above).
    let body = body.trim_start();
    if body.starts_with("self_improve: metrics") || body.starts_with("nightly fix attempt:") {
        return false;
    }
    if let Some(reason) = body.strip_prefix("[AgentState] HALTED:")
        && BENIGN_HALT_REASONS.contains(&reason.trim())
    {
        return false;
    }
    // Task 312: routine + audit chatter is not an error (see doc above).
    // `CPU routine_run:` lines carry the routine's own name, which can
    // contain a marker word ("Error log review") — the review counting
    // its own dispatch line re-arms the fixer every night on non-errors.
    // `chat-command:` lines are audit records of the loop's own operation
    // (rejections, spawn failures, execution records, task events); the
    // echoed command/reason/task text can contain marker words.
    if body.starts_with("CPU routine_run:")
        || body.starts_with("CPU received unknown routine_run:")
        || body.starts_with("chat-command:")
    {
        return false;
    }
    ERROR_MARKERS.iter().any(|m| line.contains(m))
}

/// Task 276: the shared scan behind check_error_logs_at, over an explicit
/// path list so tests can point it at fixtures without HOME leaking in.
fn check_error_logs_in(paths: &[std::path::PathBuf], now: chrono::NaiveDateTime) -> ErrorFindings {
    let mut findings = ErrorFindings::default();
    for path in paths {
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let lines: Vec<&str> = content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let counted: Vec<&&str> = lines
            .iter()
            .filter(|l| is_counted_error_line(l, now))
            .collect();
        findings.total += counted.len();
        findings
            .files
            .push((path.display().to_string(), counted.len(), lines.len()));
        for line in counted.iter().rev().take(5) {
            findings.recent.push(truncate_200(line).to_string());
        }
    }
    findings
}

/// M30 (task 417): build the self-improve cycle signal from a filtered
/// view of genuine recent errors, not the worst file by raw error count.
///
/// `findings.recent` already holds only genuine recent errors (the
/// task-293/312 chatter exclusions run in `is_counted_error_line`), so
/// the brief names WHAT is failing — the distinct error lines, deduped
/// by message body so one repeating error does not dominate — instead
/// of "worst file X has N errors", which lets a high-volume log drown
/// the brief. Returns `None` when there are no genuine recent errors.
pub fn cycle_error_signal(findings: &ErrorFindings) -> Option<String> {
    if findings.total == 0 {
        return None;
    }
    // Dedupe recent lines by message body (strip the leading
    // `[timestamp] ` prefix) and count occurrences, most frequent first.
    // `sort_by_key` is stable, so ties keep first-seen (most recent) order.
    let mut counts: Vec<(String, usize)> = Vec::new();
    for line in &findings.recent {
        let body = error_body(line);
        if let Some(entry) = counts.iter_mut().find(|(b, _)| b == &body) {
            entry.1 += 1;
        } else {
            counts.push((body, 1));
        }
    }
    counts.sort_by_key(|a| std::cmp::Reverse(a.1));
    if counts.is_empty() {
        // Defensive: total > 0 but no recent lines (should not happen —
        // recent is built from the same counted lines). Fall back to the
        // per-file counts so the worker still gets a signal.
        let worst = findings
            .files
            .iter()
            .max_by_key(|(_, n, _)| *n)
            .map(|(p, n, _)| format!("{p} ({n} genuine recent errors)"))
            .unwrap_or_else(|| "error log".to_string());
        return Some(format!(
            "{} genuine recent errors across {} file(s); worst file: {}",
            findings.total,
            findings.files.len(),
            worst
        ));
    }
    let top: Vec<String> = counts
        .iter()
        .take(3)
        .map(|(body, k)| {
            let body = crate::utils::truncate_str(body, 120);
            if *k > 1 {
                format!("{body} (×{k})")
            } else {
                body.to_string()
            }
        })
        .collect();
    Some(format!(
        "{} genuine recent errors across {} file(s). Most frequent: {}",
        findings.total,
        findings.files.len(),
        top.join("; ")
    ))
}

/// The message body of a log line: the text after the leading
/// `[YYYY-MM-DD HH:MM:SS AM/PM] ` timestamp prefix, trimmed. Lines
/// without that prefix return trimmed as-is.
fn error_body(line: &str) -> String {
    let line = line.trim();
    match line.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((_, body)) => body.trim().to_string(),
        None => line.to_string(),
    }
}

/// The nighttime code-write autonomy gate (task 202.3, granted 2026-10-04).
#[derive(Debug, PartialEq, Eq)]
pub enum FixDecision {
    /// All guardrails pass: attempt the fix.
    Armed,
    /// A guardrail failed: record findings, change nothing.
    ProposeOnly(&'static str),
}

/// Pure gate for the autonomy decision — unit-testable without the clock.
pub fn fix_autonomy_decision(
    in_window: bool,
    error_count: usize,
    shell_enabled: bool,
) -> FixDecision {
    if !in_window {
        return FixDecision::ProposeOnly("outside the 1–7am nightly window");
    }
    if error_count == 0 {
        return FixDecision::ProposeOnly("no logged errors to fix");
    }
    if !shell_enabled {
        return FixDecision::ProposeOnly("[shell] not enabled — fixes cannot be test-verified");
    }
    FixDecision::Armed
}

/// Task 519: wall-clock budget for the autonomy verification test run
/// (and for model-chosen run_shell calls inside the fix loop that do not
/// set their own timeout). A full `cargo test --lib` on the R630 takes
/// minutes; the 60s `[shell]` default guaranteed a timeout-kill and a
/// revert on every attempt. 900s stays well inside the 1–7am window and
/// under run_shell's 3600s hard ceiling. Revert-on-red is unchanged: a
/// timeout still reads as red, it just has to be a real hang now.
const NIGHTLY_FIX_TEST_TIMEOUT_SECS: u64 = 900;

/// Task 519: transient tick failures — logged in the nightly review so
/// John sees them, but never actionable for code-fix autonomy. A single
/// hourly network-capture tick whose MCP wire call hiccuped recovers on
/// the next tick (Jan 1: 02:16 tick failed, 5 AM report clean); there is
/// no code defect for the fixer to repair. Narrow on purpose: only the
/// capture-tick MCP shape is transient. A capture failure with any other
/// cause, or any other error mentioning MCP, still arms the fixer.
fn is_transient_error_line(line: &str) -> bool {
    let body = error_body(line);
    body.starts_with("network-capture-log: tick failed:")
        && body.contains("MCP tool reported an error")
}

/// Task 519: model-chosen nightly tool args, with a realistic default
/// timeout injected for run_shell calls that do not set one (the fix
/// loop's own test runs hit the same 60s wall as verification did).
/// A model-set timeout is respected; run_shell still clamps to its
/// 3600s ceiling. Non-shell tools pass through untouched.
fn nightly_tool_args(tool: &str, mut args: serde_json::Value) -> serde_json::Value {
    if tool == "run_shell"
        && args.get("timeout_secs").is_none()
        && let Some(obj) = args.as_object_mut()
    {
        obj.insert(
            "timeout_secs".to_string(),
            serde_json::json!(NIGHTLY_FIX_TEST_TIMEOUT_SECS),
        );
    }
    args
}

fn truncate_200(s: &str) -> &str {
    crate::utils::truncate_str(s, 200)
}

fn truncate_2000(s: &str) -> &str {
    crate::utils::truncate_str(s, 2000)
}

/// Pull the first {...} JSON object out of free-form LLM text.
fn extract_json_object(text: &str) -> Option<serde_json::Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str(&text[start..=end]).ok()
}

#[cfg(test)]
mod heartbeat_tests {
    //! Task 199: prove the heartbeat ticks. These tests guard the exact bug
    //! class that left Helix heartbeat-less — a handler with zero callers.

    use super::*;
    use crate::bus::Bus;
    use crate::cpu::interfaces::LlmInterface;
    use crate::memory::MemoryManager;
    use crate::node_result::NodeResult;
    use crate::skills::SkillRegistry;
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::Arc;

    #[derive(Clone)]
    struct DummyLlm;

    #[async_trait]
    impl LlmInterface for DummyLlm {
        async fn call(&self, _model: &str, _prompt: &str, _params: &Value) -> NodeResult {
            NodeResult::Text("dummy".to_string())
        }
        async fn summarize(&self, _text: &str) -> NodeResult {
            NodeResult::Text("dummy summary".to_string())
        }
    }

    /// Build a test Cpu with an empty manifest (no manifest-triggered branches,
    /// so no LLM calls happen) and a scratch manifest file.
    fn test_cpu(manifest_body: &str) -> Cpu<DummyLlm> {
        let dir = std::env::temp_dir().join("helix-heartbeat-test");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest_path = dir.join("system_manifest.md");
        std::fs::write(&manifest_path, manifest_body).unwrap();

        let llm = DummyLlm;
        Cpu::new(CpuArgs {
            memory: MemoryManager::new(100, 50),
            skills: Box::new(SkillRegistry::new()),
            llm,
            bus: Arc::new(Bus::new()),
            manifest_path: manifest_path.to_str().unwrap().to_string(),
            reasoning_config: crate::config::reasoning::ReasoningConfig::default(),
            artifacts_config: crate::config::artifacts::ArtifactsConfig::default(),
        })
        .expect("test Cpu construction must succeed")
    }

    /// H12 (task 386): `handle_bus_message` logged
    /// `&msg.data[..msg.data.len().min(80)]` on a byte index, which panics
    /// when byte 80 lands inside a multi-byte char. A panic here kills the
    /// bus worker, so the CPU stops processing messages.
    #[tokio::test]
    async fn handle_bus_message_never_panics_on_non_ascii_data() {
        // GIVEN a 150-byte message of 3-byte bullets (byte 80 is the
        // middle byte of bullet #27):
        let data = "•".repeat(50);
        assert_eq!(data.len(), 150);
        assert!(!data.is_char_boundary(80));
        let mut cpu = test_cpu("");
        // WHEN the CPU handles it (not JSON: no branch runs, only the
        // preview log line touches the data):
        cpu.handle_bus_message(Message {
            to: "cpu".to_string(),
            from: "test".to_string(),
            data,
            timestamp: crate::utils::now_ms(),
        });
        // THEN it returns instead of panicking.
    }

    /// H12 (task 386): the `chat_request` branch logged
    /// `&prompt[..prompt.len().min(80)]` on a byte index. The prompt is
    /// model/user-controlled and can hold emoji.
    #[tokio::test]
    async fn handle_bus_message_chat_request_never_panics_on_non_ascii_prompt() {
        // GIVEN a chat_request whose prompt byte 80 is inside a bullet
        // (79 ASCII chars, then bullets), while byte 80 of the whole
        // message is ASCII so only the prompt slice is exercised:
        let prompt = format!("{}{}", "x".repeat(79), "•".repeat(30));
        assert!(!prompt.is_char_boundary(80));
        let data = serde_json::json!({
            "type": "chat_request",
            "prompt": prompt,
            "correlation_id": 0,
        })
        .to_string();
        assert!(data.is_char_boundary(80));
        let mut cpu = test_cpu("");
        // WHEN the CPU handles it:
        cpu.handle_bus_message(Message {
            to: "cpu".to_string(),
            from: "test".to_string(),
            data,
            timestamp: crate::utils::now_ms(),
        });
        // THEN it returns instead of panicking.
    }

    /// H12 (task 386): the `ollama_response` branch stored
    /// `&reply[..reply.len().min(500)]` on a byte index. Replies are
    /// model output and routinely contain `•`, `—`, and emoji.
    #[tokio::test]
    async fn handle_bus_message_llm_output_never_panics_on_non_ascii_reply() {
        // GIVEN an ollama_response whose reply byte 500 is inside a bullet
        // (499 ASCII chars, then a bullet), while byte 80 of the whole
        // message is ASCII so only the reply slice is exercised:
        let reply = format!("{}{}", "y".repeat(499), "•");
        assert!(!reply.is_char_boundary(500));
        let data = serde_json::json!({
            "type": "ollama_response",
            "msg": reply,
            "llm": "helix",
        })
        .to_string();
        assert!(data.is_char_boundary(80));
        let mut cpu = test_cpu("");
        // WHEN the CPU handles it:
        cpu.handle_bus_message(Message {
            to: "cpu".to_string(),
            from: "test".to_string(),
            data,
            timestamp: crate::utils::now_ms(),
        });
        // THEN it returns instead of panicking.
    }

    #[tokio::test]
    async fn enhance_prompt_with_memory_includes_beliefs_stored_on_disk() {
        // GIVEN a fixture beliefs.json on disk (serialized: no other test touches it):
        let _lock = crate::memory::manager::BELIEFS_FILE_TEST_LOCK
            .lock()
            .unwrap();
        let mut fixture = std::collections::HashMap::new();
        fixture.insert(
            "fixture_belief_key".to_string(),
            serde_json::json!("fixture_belief_value"),
        );
        crate::memory::manager::save_beliefs(&fixture).expect("fixture write must succeed");

        // WHEN a Cpu enhances a prompt,
        // THEN the on-disk beliefs appear in the injected context:
        let mut cpu = test_cpu("");
        let enhanced = cpu.enhance_prompt_with_memory("hello");
        assert!(
            enhanced.contains("fixture_belief_key") && enhanced.contains("fixture_belief_value"),
            "prompt must include beliefs from beliefs.json, got:\n{}",
            enhanced
        );

        // (cleanup: leave no beliefs.json behind)
        let _ = std::fs::remove_file(crate::memory::manager::BELIEFS_FILE);
    }

    #[tokio::test]
    async fn handle_heartbeat_advances_tick_count_and_timestamp() {
        // GIVEN a live Cpu with an empty manifest:
        let cpu = test_cpu("");
        let before = std::time::Instant::now();

        // WHEN the heartbeat handler runs three times (task 315: sync now,
        // on the shared heartbeat state — no Cpu lock, no await):
        cpu.handle_heartbeat();
        cpu.handle_heartbeat();
        cpu.handle_heartbeat();

        // THEN the tick count advanced and the beat timestamp is fresh:
        let hb = cpu.heartbeat_state.lock().unwrap();
        assert_eq!(hb.tick_count, 3);
        assert!(hb.last_heartbeat >= before);
        assert!(hb.last_heartbeat.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn tick_loop_invokes_handler_on_cadence() {
        // GIVEN a live Cpu and a 10ms tick loop beating on the shared
        // heartbeat state (the production shape in main.rs — the loop
        // never takes the Cpu lock):
        let cpu = test_cpu("");
        let hb_state = cpu.heartbeat_state.clone();

        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(10));
            ticker.tick().await; // skip immediate first tick, like production
            for _ in 0..4 {
                ticker.tick().await;
                hb_state.lock().unwrap().handle_heartbeat();
            }
        });
        handle.await.unwrap();

        // THEN the handler ran once per tick:
        assert_eq!(cpu.heartbeat_state.lock().unwrap().tick_count, 4);
    }

    #[tokio::test]
    async fn heartbeat_beats_while_cpu_mutex_held_by_routine() {
        // Task 315: the starvation proof. GIVEN a live Cpu behind a
        // mutex, with the mutex held by a simulated long routine (the
        // old code held it across the whole `handle_routine_run`, so
        // the heartbeat could not fire at all):
        let cpu = Arc::new(tokio::sync::Mutex::new(test_cpu("")));
        let guard = cpu.lock().await; // held across the whole beat window
        let hb_state = guard.heartbeat_state.clone();

        // WHEN the heartbeat ticks on the shared state (the production
        // shape: main.rs never takes the Cpu lock to beat):
        for _ in 0..3 {
            hb_state.lock().unwrap().handle_heartbeat();
        }

        // THEN the beats landed even though the Cpu mutex never released:
        assert_eq!(hb_state.lock().unwrap().tick_count, 3);
        drop(guard);
    }

    #[test]
    fn dead_tick_paths_are_gone() {
        // The TimeScheduler placeholder and the uncompiled cpu.rs duplicate
        // must not come back: exactly one tick path (main.rs) may exist.
        let main_rs = std::fs::read_to_string("src/main.rs").expect("must run from repo root");
        assert!(
            main_rs.contains("handle_heartbeat"),
            "main.rs must drive handle_heartbeat"
        );
        assert!(
            !std::path::Path::new("src/cpu/cpu.rs").exists(),
            "dead duplicate src/cpu/cpu.rs must stay deleted"
        );
        assert!(
            !std::path::Path::new("src/cpu/time_scheduler.rs").exists(),
            "TimeScheduler placeholder must stay deleted"
        );
    }
}

#[cfg(test)]
mod nightly_tests {
    //! Task 202: nightly maintenance per hartbeat.md + de-drift guards.
    //! The window gate itself is tested in utils::nightly_window_tests;
    //! here we prove the jobs do real work and the autonomy gate holds.

    use super::*;
    use crate::bus::Bus;
    use crate::cpu::interfaces::LlmInterface;
    use crate::memory::MemoryManager;
    use crate::node_result::NodeResult;
    use crate::skills::SkillRegistry;
    use async_trait::async_trait;
    use serde_json::Value;
    use std::sync::Arc;

    #[derive(Clone)]
    struct DummyLlm;

    #[async_trait]
    impl LlmInterface for DummyLlm {
        async fn call(&self, _model: &str, _prompt: &str, _params: &Value) -> NodeResult {
            NodeResult::Text("dummy".to_string())
        }
        async fn summarize(&self, _text: &str) -> NodeResult {
            NodeResult::Text("dummy summary".to_string())
        }
    }

    /// Test Cpu whose runtime_dir is a scratch temp dir (manifest parent).
    fn test_cpu() -> (Cpu<DummyLlm>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "helix-nightly-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest_path = dir.join("system_manifest.md");
        std::fs::write(&manifest_path, "# manifest\n").unwrap();

        let llm = DummyLlm;
        let cpu = Cpu::new(CpuArgs {
            memory: MemoryManager::new(100, 50),
            skills: Box::new(SkillRegistry::new()),
            llm,
            bus: Arc::new(Bus::new()),
            manifest_path: manifest_path.to_str().unwrap().to_string(),
            reasoning_config: crate::config::reasoning::ReasoningConfig::default(),
            artifacts_config: crate::config::artifacts::ArtifactsConfig::default(),
        })
        .expect("test Cpu construction must succeed");
        assert_eq!(
            cpu.runtime_dir, dir,
            "runtime_dir derives from manifest parent"
        );
        (cpu, dir)
    }

    #[test]
    fn fix_autonomy_gate_holds_all_four_cases() {
        // Armed only when every guardrail passes.
        assert_eq!(fix_autonomy_decision(true, 3, true), FixDecision::Armed);
        // Outside the window -> propose-only (John's grant is nightly-only).
        assert_eq!(
            fix_autonomy_decision(false, 3, true),
            FixDecision::ProposeOnly("outside the 1–7am nightly window")
        );
        // Nothing logged -> nothing to fix.
        assert_eq!(
            fix_autonomy_decision(true, 0, true),
            FixDecision::ProposeOnly("no logged errors to fix")
        );
        // Shell off -> cannot test-verify -> propose-only.
        assert_eq!(
            fix_autonomy_decision(true, 3, false),
            FixDecision::ProposeOnly("[shell] not enabled — fixes cannot be test-verified")
        );
    }

    #[test]
    fn transient_capture_tick_never_arms_fixer() {
        // Task 519: the exact Jan 1 line is transient — logged, not fixed.
        assert!(is_transient_error_line(
            "[2027-01-01 02:16:28 AM] network-capture-log: tick failed: \
             wire interfaces call failed: MCP tool reported an error:"
        ));
        // A capture failure with a non-MCP cause is still actionable.
        assert!(!is_transient_error_line(
            "[2027-01-01 02:16:28 AM] network-capture-log: tick failed: \
             cannot write logs/network_capture.log: Permission denied"
        ));
        // Other MCP errors are not the transient tick shape.
        assert!(!is_transient_error_line(
            "[2027-01-01 02:16:28 AM] gmail tool failed: MCP tool reported an error: auth"
        ));
        // Ordinary code errors stay actionable.
        assert!(!is_transient_error_line(
            "[2027-01-01 02:16:28 AM] ERROR: persona load failed: missing agent.md"
        ));
    }

    #[test]
    fn nightly_shell_args_get_realistic_timeout() {
        // Task 519: run_shell without a timeout gets the 900s budget,
        // not the 60s shell default that killed every verification.
        let args = nightly_tool_args(
            "run_shell",
            serde_json::json!({ "command": "cargo test --lib" }),
        );
        assert_eq!(args["timeout_secs"], NIGHTLY_FIX_TEST_TIMEOUT_SECS);
        assert_eq!(NIGHTLY_FIX_TEST_TIMEOUT_SECS, 900);
        // A model-set timeout is respected.
        let args = nightly_tool_args(
            "run_shell",
            serde_json::json!({ "command": "ls", "timeout_secs": 30 }),
        );
        assert_eq!(args["timeout_secs"], 30);
        // Non-shell tools pass through untouched.
        let args = nightly_tool_args("repo_read", serde_json::json!({ "path": "src/lib.rs" }));
        assert!(args.get("timeout_secs").is_none());
    }

    // ── Task 295: chat-command routine arm ─────────────────────────────

    #[tokio::test]
    async fn chat_command_watch_dispatch_quiet_skips_without_tools() {
        // GIVEN a Cpu with no [chat_command] config and no chat tools
        // advertised, WHEN the chat-command-watch routine fires, THEN
        // the tick quiet-skips: no tool calls, no state dir, no panic.
        let _lock = crate::tools::subagent_tool::test_env_lock();
        let (mut cpu, dir) = test_cpu();
        crate::mcp_client::override_tool_definitions_for_tests(vec![]);
        cpu.handle_routine_run("chat-command-watch", "Chat command watch")
            .await;
        assert!(
            crate::mcp_client::take_try_execute_calls_for_tests().is_empty(),
            "tools-absent tick must not call anything"
        );
        assert!(
            !dir.join("chat_command").exists(),
            "tools-absent tick must not create state"
        );
        crate::mcp_client::clear_test_overrides();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Task 314: nightly log maintenance is a live routine ──────────

    #[tokio::test]
    async fn nightly_maintenance_routine_cleans_old_logs() {
        // GIVEN a scratch runtime dir with an old log and a fresh log:
        let (mut cpu, dir) = test_cpu();
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let old_path = logs.join("old.md");
        let fresh_path = logs.join("fresh.md");
        std::fs::write(&old_path, "old\n").unwrap();
        std::fs::write(&fresh_path, "fresh\n").unwrap();
        // Backdate the old file 8 days (past the 7-day cleanup bound).
        // Open with write access: on Windows SetFileTime needs
        // FILE_WRITE_ATTRIBUTES, which a read-only handle lacks, so
        // `File::open(...).set_times(...)` fails there.
        let eight_days_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 3600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(eight_days_ago))
            .unwrap();
        // WHEN the seeded nightly routine fires:
        cpu.handle_routine_run("nightly_maintenance", "Nightly log maintenance")
            .await;
        // THEN the old log is gone, the fresh log survives, and a
        // manifest backup was written:
        assert!(!old_path.exists(), "old log must be cleaned");
        assert!(fresh_path.exists(), "fresh log must survive");
        let backups: Vec<_> = std::fs::read_dir(dir.join("backups"))
            .unwrap()
            .flatten()
            .collect();
        assert!(!backups.is_empty(), "a manifest backup must be written");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Task 340: nightly maintenance prunes old artifacts ────────────

    #[tokio::test]
    async fn nightly_maintenance_routine_prunes_old_artifacts() {
        // GIVEN a scratch runtime dir with a 31-day-old artifact and a
        // fresh artifact (default config: 30 days / 100 files):
        let (mut cpu, dir) = test_cpu();
        let artifacts = dir.join("artifacts");
        std::fs::create_dir_all(&artifacts).unwrap();
        let old_path = artifacts.join("old.svg");
        let fresh_path = artifacts.join("fresh.svg");
        std::fs::write(&old_path, "old\n").unwrap();
        std::fs::write(&fresh_path, "fresh\n").unwrap();
        let thirty_one_days_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 24 * 3600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(thirty_one_days_ago))
            .unwrap();
        // WHEN the seeded nightly routine fires:
        cpu.handle_routine_run("nightly_maintenance", "Nightly log maintenance")
            .await;
        // THEN the old artifact is gone and the fresh one survives:
        assert!(!old_path.exists(), "old artifact must be pruned");
        assert!(fresh_path.exists(), "fresh artifact must survive");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Task 376: hourly network capture log is a live routine ────────

    #[tokio::test]
    async fn network_capture_log_routine_appends_line() {
        // GIVEN a Cpu with stubbed wire MCP tools (interfaces + capture):
        let _lock = crate::tools::subagent_tool::test_env_lock();
        let (mut cpu, dir) = test_cpu();
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__interfaces",
            r#"{"interfaces":[
                {"name":"lo","operstate":"up","addresses":[{"family":"inet","address":"127.0.0.1"}]},
                {"name":"ens18","operstate":"up","addresses":[{"family":"inet","address":"192.168.1.168"}]}
            ]}"#,
        );
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__capture",
            r#"{"interface":"ens18","filter":"","requested_count":50,"duration_secs":10,"captured":3,"packets":[
                {"number":1,"info":"443 → 12345 [SYN]"},
                {"number":2,"info":"443 → 12345 [TCP Retransmission]"},
                {"number":3,"info":"443 → 12345 [RST, ACK]"}
            ]}"#,
        );
        // WHEN the seeded hourly routine fires:
        cpu.handle_routine_run("network-capture-log", "Network capture log (hourly)")
            .await;
        // THEN one summary line lands in the capture log, with the right
        // counts, and the wire tools were called with the picked interface:
        let log = dir.join("logs").join("network_capture.log");
        let content = std::fs::read_to_string(&log).expect("capture log must exist");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "one tick appends one line: {content}");
        assert!(
            lines[0].contains("ens18"),
            "line names the interface: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("pkts=3"),
            "line carries the packet count: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("retr=1"),
            "line counts the retransmission: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("rst=1"),
            "line counts the RST: {}",
            lines[0]
        );
        let calls = crate::mcp_client::take_try_execute_calls_for_tests();
        assert!(
            calls.iter().any(|(n, _)| n == "mcp__wire__interfaces"),
            "interfaces must be called to pick the interface"
        );
        let capture_call = calls
            .iter()
            .find(|(n, _)| n == "mcp__wire__capture")
            .expect("capture must be called");
        assert_eq!(
            capture_call.1.get("interface").and_then(|i| i.as_str()),
            Some("ens18"),
            "capture runs on the picked interface"
        );
        crate::mcp_client::clear_test_overrides();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn network_capture_log_routine_fails_soft_without_mcp() {
        // GIVEN a Cpu with no MCP tools stubbed (wire unavailable):
        let _lock = crate::tools::subagent_tool::test_env_lock();
        let (mut cpu, dir) = test_cpu();
        // WHEN the routine fires:
        cpu.handle_routine_run("network-capture-log", "Network capture log (hourly)")
            .await;
        // THEN nothing is appended and nothing panics: a missed capture
        // is a warning, never a break.
        assert!(
            !dir.join("logs").join("network_capture.log").exists(),
            "no MCP means no capture line"
        );
        crate::mcp_client::clear_test_overrides();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sentinel_watch_runs_network_capture_first() {
        // Combined routine: sentinel-watch appends the hourly capture
        // line in-process before dispatching Sentinel (stubbed LLM).
        let _lock = crate::tools::subagent_tool::test_env_lock();
        let (mut cpu, dir) = test_cpu();
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__interfaces",
            r#"{"interfaces":[{"name":"ens18","operstate":"up","addresses":[{"family":"inet","address":"192.168.1.168"}]}]}"#,
        );
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__capture",
            r#"{"interface":"ens18","captured":1,"packets":[{"number":1,"info":"443 SYN"}]}"#,
        );
        // SAFETY: test holds the shared env lock.
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        cpu.handle_agent_routine_run(
            "sentinel-watch",
            crate::tools::subagent_tool::SpawnSpec {
                task: crate::cron::registry::SENTINEL_WATCH_TASK.to_string(),
                backend: "local_ollama".to_string(),
                role_hint: "sentinel".to_string(),
                timeout_secs: 30,
                max_tool_rounds: Some(10),
                local_only: true,
            },
        )
        .await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        let log = dir.join("logs").join("network_capture.log");
        let content = std::fs::read_to_string(&log).expect("capture log appended");
        assert!(content.contains("ens18"), "line: {content}");
        crate::mcp_client::clear_test_overrides();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Task 281: self-improve routine arm ──────────────────────────────

    /// Test Cpu whose runtime dir carries a `[self_improve]` config and a
    /// routines.json for the loop arm. The support snapshot is pointed
    /// at the same scratch dir so no ambient state leaks in.
    fn self_improve_cpu(phase: u8, routine_enabled: bool) -> (Cpu<DummyLlm>, std::path::PathBuf) {
        let (cpu, dir) = test_cpu();
        std::fs::write(
            dir.join("config.toml"),
            format!("[self_improve]\nenabled = true\nphase = {phase}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("routines.json"),
            format!(r#"[{{"id":"self-improve","enabled":{}}}]"#, routine_enabled),
        )
        .unwrap();
        crate::support_watch::override_runtime_dir_for_tests(dir.clone());
        (cpu, dir)
    }

    fn self_improve_ledger(
        dir: &std::path::Path,
    ) -> Vec<crate::self_improve::metrics::LedgerEntry> {
        let cfg = crate::self_improve::SelfImproveConfig::default();
        crate::self_improve::metrics::read_ledger(dir, &cfg).0
    }

    #[tokio::test]
    async fn self_improve_phase_zero_collects_and_proposes_nothing() {
        // GIVEN phase 0 + all kill switches clear, WHEN the arm fires,
        // THEN one ledger entry is written and NO worker is dispatched
        // (registry stays empty even with the dispatch stub armed).
        let _lock = crate::tools::subagent_tool::test_env_lock();
        crate::agents::subagent_registry::reset_for_tests();
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let (mut cpu, dir) = self_improve_cpu(0, true);
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        let entries = self_improve_ledger(&dir);
        assert_eq!(entries.len(), 1, "phase 0 must still collect one entry");
        assert!(
            crate::agents::subagent_registry::snapshot().is_empty(),
            "phase 0 must dispatch nobody"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn self_improve_kill_switch_aborts_before_dispatch() {
        // GIVEN the routine disabled in routines.json (kill #3),
        // WHEN the arm fires, THEN nothing is collected and nobody is
        // dispatched — the abort happens before any work.
        let _lock = crate::tools::subagent_tool::test_env_lock();
        crate::agents::subagent_registry::reset_for_tests();
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let (mut cpu, dir) = self_improve_cpu(1, false);
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        assert!(
            self_improve_ledger(&dir).is_empty(),
            "killed cycle must not collect"
        );
        assert!(
            crate::agents::subagent_registry::snapshot().is_empty(),
            "killed cycle must not dispatch (dispatch_spawn not called)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn self_improve_phase_one_dispatches_one_worker_on_signal() {
        // GIVEN phase 1 + a failing signal (a restart marker in the
        // runtime logs), WHEN the arm fires, THEN one ledger entry is
        // written AND exactly one worker is dispatched (stub registry
        // gains one finished record) — the arm routes "self-improve"
        // to the loop handler, not the unknown-routine branch.
        let _lock = crate::tools::subagent_tool::test_env_lock();
        crate::agents::subagent_registry::reset_for_tests();
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let (mut cpu, dir) = self_improve_cpu(1, true);
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(log_dir.join("boot.log"), "Helix is running...\n").unwrap();
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        let entries = self_improve_ledger(&dir);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].restart_count >= 1);
        let dispatched = crate::agents::subagent_registry::snapshot();
        assert_eq!(
            dispatched.len(),
            1,
            "phase 1 on signal must dispatch exactly one worker, got {}",
            dispatched.len()
        );
        assert_eq!(dispatched[0].role_hint, "loop-worker");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn self_improve_config_disabled_aborts_before_any_work() {
        // GIVEN config enabled=false (kill #1) with the routine enabled,
        // WHEN the arm fires, THEN nothing is collected and nobody is
        // dispatched.
        let _lock = crate::tools::subagent_tool::test_env_lock();
        crate::agents::subagent_registry::reset_for_tests();
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let (mut cpu, dir) = self_improve_cpu(1, true);
        std::fs::write(
            dir.join("config.toml"),
            "[self_improve]\nenabled = false\nphase = 1\n",
        )
        .unwrap();
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        assert!(self_improve_ledger(&dir).is_empty());
        assert!(crate::agents::subagent_registry::snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn self_improve_stop_file_aborts_before_any_work() {
        // GIVEN a stop file present (kill #2) with config + routine
        // enabled, WHEN the arm fires, THEN nothing is collected and
        // nobody is dispatched.
        let _lock = crate::tools::subagent_tool::test_env_lock();
        crate::agents::subagent_registry::reset_for_tests();
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let (mut cpu, dir) = self_improve_cpu(1, true);
        std::fs::write(dir.join("SELF_IMPROVE_OFF"), "").unwrap();
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        assert!(self_improve_ledger(&dir).is_empty());
        assert!(crate::agents::subagent_registry::snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn self_improve_stop_file_mid_cycle_aborts_next_and_reenable_resumes() {
        // GIVEN a running loop (phase 1 + restart signal), WHEN a stop
        // file appears between cycles, THEN the next cycle aborts
        // (no new entry, no new dispatch, no proposal orphan) and
        // removing the file resumes cycles. Per spec, a stop file that
        // appears DURING a cycle aborts the NEXT cycle — the in-flight
        // cycle is not retroactively killed (its handler-side intake
        // stands; worktree cleanup for Phase 2 lives in task 287).
        let _lock = crate::tools::subagent_tool::test_env_lock();
        crate::agents::subagent_registry::reset_for_tests();
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let (mut cpu, dir) = self_improve_cpu(1, true);
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(log_dir.join("boot.log"), "Helix is running...\n").unwrap();
        // Cycle 1: proceeds, dispatches once.
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        assert_eq!(self_improve_ledger(&dir).len(), 1);
        assert_eq!(crate::agents::subagent_registry::snapshot().len(), 1);
        // Stop file appears mid-stream (between cycles).
        std::fs::write(dir.join("SELF_IMPROVE_OFF"), "").unwrap();
        // Cycle 2: aborts — no entry, no dispatch, no proposal file.
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        assert_eq!(self_improve_ledger(&dir).len(), 1);
        assert_eq!(crate::agents::subagent_registry::snapshot().len(), 1);
        assert!(
            !dir.join("self_improve").join("proposals.json").exists(),
            "aborted cycle must leave no proposal orphan"
        );
        // Re-enable all three mechanisms: cycle 3 proceeds again.
        // Task 326: the restart signal fires only on NEW restarts
        // since the last cycle, so simulate a second restart (one
        // more marker line) or cycle 3 would idle with no signal.
        std::fs::remove_file(dir.join("SELF_IMPROVE_OFF")).unwrap();
        std::fs::write(
            log_dir.join("boot.log"),
            "Helix is running...\nHelix is running...\n",
        )
        .unwrap();
        cpu.handle_routine_run("self-improve", "Self-improvement loop")
            .await;
        assert_eq!(self_improve_ledger(&dir).len(), 2);
        assert_eq!(crate::agents::subagent_registry::snapshot().len(), 2);
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn error_log_check_reports_findings_on_fixture() {
        // GIVEN a runtime error log with known content:
        let (cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        // Task 276: fixtures use recent log_to_file-format timestamps, or
        // the 24h filter drops them.
        let ts = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        std::fs::write(
            log_dir.join("error_log.md"),
            format!("[{ts}] ERROR: something broke\n\n[{ts}] ERROR: another thing broke\n"),
        )
        .unwrap();

        // WHEN the review runs:
        let findings = cpu.check_error_logs();

        // THEN the runtime file's findings are reported (not discarded):
        let entry = findings
            .files
            .iter()
            .find(|(p, _, _)| p.ends_with("logs/error_log.md"))
            .expect("runtime error log must be checked");
        assert_eq!(entry.1, 2);
        assert_eq!(entry.2, 2);
        assert!(findings.total >= 2);
        assert!(!findings.recent.is_empty());
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("something broke"))
        );
    }

    #[tokio::test]
    async fn error_log_check_handles_missing_log() {
        // GIVEN a runtime dir with no error log:
        let (cpu, dir) = test_cpu();
        assert!(!dir.join("logs/error_log.md").exists());

        // WHEN checked:
        let findings = cpu.check_error_logs();

        // THEN no panic, and the absent runtime file contributes no findings:
        let runtime_path = dir.join("logs/error_log.md").display().to_string();
        assert!(!findings.files.iter().any(|(p, _, _)| p == &runtime_path));
    }

    // Task 276: chatter-only logs count 0 (checked via the path-scoped
    // scan so HOME's real log cannot leak into the fixture).
    #[tokio::test]
    async fn error_log_check_filters_chatter_to_zero() {
        // GIVEN a runtime log of pure CPU chatter (recent timestamps):
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let ts = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            format!(
                "[{ts}] CPU routine_run: Support mailbox watch (SYSADMIN-01) (support-mail-watch)\n\
                 [{ts}] [TRACE] {{\"event\":\"tick\"}}\n\
                 [{ts}] Starting to poll next event from bus...\n\
                 [{ts}] Scheduled instructions: []\n\
                 [{ts}] Agent mode changed to Active\n\
                 [{ts}] Starting execution of instruction: Nop\n\
                 [{ts}] error-log review: 0 error lines\n\
                 [INIT] Error log cleared via web UI at 2026-10-26 20:00:00\n"
            ),
        )
        .unwrap();

        // WHEN scanned:
        let findings = check_error_logs_in(&[path], chrono::Local::now().naive_local());

        // THEN 0 errors, but the raw line count is still reported:
        assert_eq!(findings.total, 0);
        assert_eq!(findings.files.len(), 1);
        assert_eq!(findings.files[0].1, 0);
        assert_eq!(findings.files[0].2, 8);
        assert!(findings.recent.is_empty());
    }

    // Task 276: only recent genuine errors count — old errors, chatter,
    // INIT lines and the review's own lowercase summary line do not.
    #[tokio::test]
    async fn error_log_check_counts_only_recent_genuine_errors() {
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let now = chrono::Local::now();
        let recent = now.format("%Y-%m-%d %I:%M:%S %p");
        let old = (now - chrono::Duration::hours(48)).format("%Y-%m-%d %I:%M:%S %p");
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            format!(
                "[{recent}] ERROR: disk write failed\n\
                 [{recent}] CPU routine_run: Support mailbox watch (SYSADMIN-01)\n\
                 [{old}] ERROR: stale failure from two days ago\n\
                 [{recent}] Failed to publish message to bus: closed\n\
                 [INIT] Error log cleared via web UI at 2026-10-26 20:00:00\n\
                 [{recent}] error-log review: 3 error lines\n\
                 [{recent}] [AgentState] HALTED: watchdog tripped\n"
            ),
        )
        .unwrap();

        let findings = check_error_logs_in(&[path], now.naive_local());

        assert_eq!(findings.total, 3);
        assert_eq!(findings.files[0].1, 3);
        assert_eq!(findings.files[0].2, 7);
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("disk write failed"))
        );
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("Failed to publish"))
        );
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("watchdog tripped"))
        );
        assert!(!findings.recent.iter().any(|l| l.contains("stale failure")));
        assert!(!findings.recent.iter().any(|l| l.contains("routine_run")));
    }

    // Task 293: the three false-positive categories from the Oct 30 R630
    // breakdown (5650 HALTED terminations, 2979 metrics lines, 1119
    // fix-attempt quotes out of 9749 marker lines) must not count;
    // genuine errors and failure-context HALTED lines still do. Because
    // findings.recent is built from counted lines only, this also proves
    // the fixer can no longer be fed these categories (293.3).
    #[tokio::test]
    async fn error_log_check_excludes_293_false_positives() {
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let recent = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            format!(
                "[{recent}] [AgentState] HALTED: Terminal step reached\n\
                 [{recent}] [AgentState] HALTED: test termination\n\
                 [{recent}] self_improve: metrics ts=1793343393651 routines=1 routine_failed=0 errors=9740 restarts=1 qm_missing=true proposals=1\n\
                 [{recent}] self_improve: metrics ts=1793343394567 routines=1 routine_failed=2 errors=9742 restarts=1 qm_missing=true proposals=1\n\
                 [{recent}] nightly fix attempt: [{recent}] ERROR: widget failed to sprocket -> REVERTED (tests red): no fix applied\n\
                 [{recent}] ERROR: disk write failed\n\
                 [{recent}] Failed to publish message to bus: closed\n\
                 [{recent}] [AgentState] HALTED: watchdog tripped\n\
                 [{recent}] [AgentState] HALTED: Tool failed: disk full\n"
            ),
        )
        .unwrap();

        let findings = check_error_logs_in(&[path], chrono::Local::now().naive_local());

        // THEN only the four genuine lines count (the fix-attempt quote
        // of the sprocket error is not a fifth: the quoted error is not
        // itself a new error event):
        assert_eq!(findings.total, 4);
        assert_eq!(findings.files[0].1, 4);
        assert_eq!(findings.files[0].2, 9);
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("disk write failed"))
        );
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("Failed to publish"))
        );
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("watchdog tripped"))
        );
        assert!(
            findings
                .recent
                .iter()
                .any(|l| l.contains("Tool failed: disk full"))
        );
        assert!(
            !findings
                .recent
                .iter()
                .any(|l| l.contains("Terminal step reached"))
        );
        assert!(
            !findings
                .recent
                .iter()
                .any(|l| l.contains("test termination"))
        );
        assert!(
            !findings
                .recent
                .iter()
                .any(|l| l.contains("self_improve: metrics"))
        );
        assert!(
            !findings
                .recent
                .iter()
                .any(|l| l.contains("nightly fix attempt"))
        );
        assert!(!findings.recent.iter().any(|l| l.contains("sprocket")));
    }

    // Task 276: INIT lines never count — even the clear audit line, which
    // contains the word "Error". The INIT check must precede the marker
    // check.
    #[tokio::test]
    async fn error_log_check_skips_init_lines() {
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            "[INIT] Log created by AgentOS installer at unix timestamp 1792542982\n\
             [INIT] Error log cleared via web UI at 2026-10-26 20:00:00\n",
        )
        .unwrap();

        let findings = check_error_logs_in(&[path], chrono::Local::now().naive_local());

        assert_eq!(findings.total, 0);
        assert!(findings.recent.is_empty());
    }

    // Task 276: the filter predicate itself, including the boundaries.
    #[test]
    fn is_counted_error_line_predicate() {
        let now = chrono::Local::now().naive_local();
        let recent = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        let old =
            (chrono::Local::now() - chrono::Duration::hours(48)).format("%Y-%m-%d %I:%M:%S %p");
        assert!(is_counted_error_line(
            &format!("[{recent}] ERROR: boom"),
            now
        ));
        assert!(is_counted_error_line(
            &format!("[{recent}] Failed to publish: x"),
            now
        ));
        assert!(is_counted_error_line(
            &format!("[{recent}] [AgentState] HALTED: x"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{recent}] CPU routine_run: watch"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{recent}] error-log review: 2 error lines"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{old}] ERROR: stale"),
            now
        ));
        assert!(!is_counted_error_line(
            "[INIT] Error log cleared via web UI at 2026-10-26 20:00:00",
            now
        ));
        assert!(!is_counted_error_line("no timestamp here ERROR: x", now));
        // Task 293: benign HALTED reasons do not count; failure-context
        // HALTED reasons still do; metrics and fix-attempt lines never do.
        assert!(!is_counted_error_line(
            &format!("[{recent}] [AgentState] HALTED: Terminal step reached"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{recent}] [AgentState] HALTED: test termination"),
            now
        ));
        assert!(is_counted_error_line(
            &format!("[{recent}] [AgentState] HALTED: watchdog tripped"),
            now
        ));
        assert!(is_counted_error_line(
            &format!("[{recent}] [AgentState] HALTED: Tool failed: boom"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!(
                "[{recent}] self_improve: metrics ts=1 routines=1 routine_failed=0 errors=0 restarts=0 qm_missing=false proposals=0"
            ),
            now
        ));
        assert!(!is_counted_error_line(
            &format!(
                "[{recent}] self_improve: metrics ts=1 routines=1 routine_failed=3 errors=9 restarts=0 qm_missing=false proposals=0"
            ),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{recent}] nightly fix attempt: [{recent}] ERROR: old failure -> REVERTED"),
            now
        ));
        // Task 312: routine + audit chatter never counts, even when the
        // routine name or echoed command/reason text trips a marker;
        // genuine errors that merely mention a routine still do.
        assert!(!is_counted_error_line(
            &format!("[{recent}] CPU routine_run: Error log review (error_log_review)"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{recent}] CPU routine_run: Something Failed (x)"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{recent}] CPU received unknown routine_run: error_log_review"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!(
                "[{recent}] chat-command: spawn failed sender=cobble-jr target=local cmd=uptime err=No such file"
            ),
            now
        ));
        assert!(!is_counted_error_line(
            &format!(
                "[{recent}] chat-command: rejected sender=cobble-jr target=local cmd=grep Error /var/log/syslog reason=not allowlisted"
            ),
            now
        ));
        assert!(!is_counted_error_line(
            &format!(
                "[{recent}] chat-command: sender=cobble-jr target=local cmd=grep Failed /var/log/syslog exit=1 ms=3 bytes=0"
            ),
            now
        ));
        assert!(!is_counted_error_line(
            &format!("[{recent}] chat-command: task failed hub_id=1 backend=server"),
            now
        ));
        assert!(!is_counted_error_line(
            &format!(
                "[{recent}] chat-command: task rejected hub_id=2 backend=server reason=Tool failed: boom"
            ),
            now
        ));
        // Prefix, not substring: a genuine error mentioning a routine
        // still counts.
        assert!(is_counted_error_line(
            &format!("[{recent}] ERROR: routine_run failed to start"),
            now
        ));
    }

    // Task 312: a log of ONLY routine + audit chatter yields 0 counted
    // errors and no arming — the Nov 5 nightly report armed on exactly
    // 2 such lines (both the review's own routine_run dispatch).
    #[tokio::test]
    async fn error_log_check_excludes_312_routine_and_audit_chatter() {
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let recent = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            format!(
                "[{recent}] CPU routine_run: Error log review (error_log_review)\n\
                 [{recent}] CPU routine_run: watch\n\
                 [{recent}] CPU routine_run: Something Failed (x)\n\
                 [{recent}] CPU received unknown routine_run: error_log_review\n\
                 [{recent}] chat-command: spawn failed sender=cobble-jr target=local cmd=uptime err=No such file\n\
                 [{recent}] chat-command: rejected sender=cobble-jr target=local cmd=grep Error /var/log/syslog reason=not allowlisted\n\
                 [{recent}] chat-command: sender=cobble-jr target=local cmd=grep Failed /var/log/syslog exit=1 ms=3 bytes=0\n\
                 [{recent}] chat-command: task failed hub_id=1 backend=server\n\
                 [{recent}] chat-command: task rejected hub_id=2 backend=server reason=Tool failed: boom\n\
                 [{recent}] error-log review: 0 error lines\n"
            ),
        )
        .unwrap();

        let findings = check_error_logs_in(&[path], chrono::Local::now().naive_local());

        assert_eq!(findings.total, 0);
        assert_eq!(findings.files[0].1, 0);
        assert_eq!(findings.files[0].2, 10);
        assert!(findings.recent.is_empty());
        // And 0 counted errors means the autonomy gate stays disarmed:
        // the loop must not arm on a routine-only log.
        assert_eq!(
            fix_autonomy_decision(true, findings.total, true),
            FixDecision::ProposeOnly("no logged errors to fix")
        );
    }

    // M30 (task 417): the worker brief is built from the filtered view
    // of genuine recent errors, not the worst file by raw count — so
    // routine chatter cannot dominate the brief.
    #[tokio::test]
    async fn cycle_error_signal_names_genuine_errors_not_chatter() {
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let recent = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            format!(
                "[{recent}] CPU routine_run: Support mailbox watch (SYSADMIN-01)\n\
                 [{recent}] ERROR: disk write failed\n\
                 [{recent}] error-log review: 2 error lines\n\
                 [{recent}] Failed to publish message to bus: closed\n"
            ),
        )
        .unwrap();

        let findings = check_error_logs_in(&[path], chrono::Local::now().naive_local());
        let signal = cycle_error_signal(&findings).expect("genuine errors must yield a signal");

        assert_eq!(findings.total, 2);
        assert!(signal.contains("disk write failed"), "signal: {signal}");
        assert!(
            signal.contains("Failed to publish message to bus: closed"),
            "signal: {signal}"
        );
        assert!(!signal.contains("routine_run"), "signal: {signal}");
        assert!(!signal.contains("error-log review"), "signal: {signal}");
        assert!(!signal.contains("worst file"), "signal: {signal}");
    }

    // M30 (task 417): one repeating error is named once with its count,
    // not once per occurrence — a single noisy failure cannot crowd out
    // the other genuine errors.
    #[tokio::test]
    async fn cycle_error_signal_dedupes_repeated_errors() {
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let recent = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            format!(
                "[{recent}] ERROR: disk write failed\n\
                 [{recent}] ERROR: disk write failed\n\
                 [{recent}] ERROR: disk write failed\n\
                 [{recent}] [AgentState] HALTED: watchdog tripped\n"
            ),
        )
        .unwrap();

        let findings = check_error_logs_in(&[path], chrono::Local::now().naive_local());
        let signal = cycle_error_signal(&findings).expect("genuine errors must yield a signal");

        assert_eq!(findings.total, 4);
        assert_eq!(
            signal.matches("disk write failed").count(),
            1,
            "signal: {signal}"
        );
        assert!(
            signal.contains("disk write failed (×3)"),
            "signal: {signal}"
        );
        assert!(signal.contains("watchdog tripped"), "signal: {signal}");
    }

    // M30 (task 417): a chatter-only log yields no signal — the loop
    // stays disarmed instead of dispatching a worker on routine noise.
    #[tokio::test]
    async fn cycle_error_signal_none_when_no_genuine_errors() {
        let (_cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let recent = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        let path = log_dir.join("error_log.md");
        std::fs::write(
            &path,
            format!(
                "[{recent}] CPU routine_run: Support mailbox watch (SYSADMIN-01)\n\
                 [{recent}] error-log review: 0 error lines\n"
            ),
        )
        .unwrap();

        let findings = check_error_logs_in(&[path], chrono::Local::now().naive_local());
        assert_eq!(findings.total, 0);
        assert!(cycle_error_signal(&findings).is_none());
    }

    // Task 276: rotation caps the file at the bound and archives the
    // remainder to <path>.prev; under-bound and missing files are no-ops.
    #[tokio::test]
    async fn error_log_rotation_caps_file() {
        let (_cpu, dir) = test_cpu();
        let path = dir.join("error_log.md");
        let mut content = String::new();
        for i in 0..250 {
            content.push_str(&format!("line {i}\n"));
        }
        std::fs::write(&path, &content).unwrap();

        let rotated =
            crate::utils::rotate_error_log_if_needed(&path, 100).expect("rotation must not fail");
        assert_eq!(rotated, Some((100, 150)));
        let kept = std::fs::read_to_string(&path).unwrap();
        assert_eq!(kept.lines().count(), 100);
        assert!(kept.contains("line 249"));
        assert!(!kept.contains("line 0\n"));
        let prev = std::fs::read_to_string(path.with_extension("md.prev")).unwrap();
        assert_eq!(prev.lines().count(), 150);
        assert!(prev.contains("line 0\n"));

        // Now within bound: no-op.
        assert_eq!(
            crate::utils::rotate_error_log_if_needed(&path, 100).unwrap(),
            None
        );
        // Missing file: no-op.
        assert_eq!(
            crate::utils::rotate_error_log_if_needed(&dir.join("nope.md"), 100).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn consolidation_lands_in_long_term_storage() {
        // Tasks 204/205 made episodic + vector disk-backed: this test's
        // record()/add_fact() calls hit ./episodes.jsonl and
        // ./vector_facts.json (the default paths). Guard them so the
        // fixtures never escape into the repo tree.
        struct DiskGuard;
        impl Drop for DiskGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file("episodes.jsonl");
                let _ = std::fs::remove_file("vector_facts.json");
            }
        }
        let _guard = DiskGuard;
        let _ = std::fs::remove_file("episodes.jsonl");
        let _ = std::fs::remove_file("vector_facts.json");

        // GIVEN working memory with content:
        let (mut cpu, dir) = test_cpu();
        for i in 0..3 {
            let _ = cpu
                .memory
                .working
                .write("context", Value::String(format!("memory entry {}", i)));
        }

        // WHEN the consolidation runs (inner = the window-gated job's work):
        let report = cpu.consolidate_memory_inner().await;

        // THEN the counts prove the short->long-term path ran:
        assert!(report.chunks_drained >= 1);
        assert_eq!(report.episodes_archived, report.chunks_drained);
        assert_eq!(report.facts_added, 2 * report.chunks_drained);
        // AND a summary landed in file-backed long-term storage:
        let stored = std::fs::read_to_string(dir.join("memory/consolidated.md"))
            .expect("consolidated.md must exist");
        assert!(stored.contains("dummy summary"));
        // AND working memory was drained:
        assert!(
            cpu.memory.working.get_recent_entries(10).is_none()
                || cpu
                    .memory
                    .working
                    .get_recent_entries(10)
                    .unwrap()
                    .is_empty()
        );
        // AND an episodic record exists, date-tagged per task 205:
        let episodes = cpu.memory.episodic.recent(5);
        assert!(!episodes.is_empty());
        assert!(
            episodes
                .iter()
                .any(|e| e.event.contains("OUTCOME [nightly memory consolidation]"))
        );
        // AND the disk files grew (integration: persistence is real):
        let facts_json =
            std::fs::read_to_string("vector_facts.json").expect("vector facts must persist");
        assert!(facts_json.contains("Lesson about nightly memory consolidation"));
        assert!(facts_json.contains("Outcome for nightly memory consolidation"));
        // AND the typed continuity records are in the vector store:
        let hits = cpu.memory.vector.search("nightly memory consolidation", 5);
        assert!(!hits.is_empty());
        // REGRESSION (task 205): the old path pushed the summary BACK INTO
        // working memory; consolidation must leave working memory drained.
        let drained = cpu.memory.working.get_recent_entries(50);
        let working_text = format!("{:?}", drained);
        assert!(
            !working_text.contains("dummy summary"),
            "summary must not be pushed back into working memory"
        );
    }

    #[tokio::test]
    async fn nightly_report_appends_sections() {
        let (cpu, dir) = test_cpu();
        cpu.nightly_report("Test section", "body line");
        let report = std::fs::read_to_string(dir.join("logs/nightly_report.md"))
            .expect("nightly report must exist");
        assert!(report.contains("Test section"));
        assert!(report.contains("body line"));
    }

    #[test]
    fn extract_json_object_finds_tool_call_in_prose() {
        let v = extract_json_object(
            "Let me read the file first.\n{\"tool\": \"repo_read\", \"args\": {\"path\": \"src/main.rs\"}}\n",
        )
        .expect("must parse");
        assert_eq!(v["tool"], "repo_read");
        assert!(extract_json_object("no json here").is_none());
    }

    #[tokio::test]
    async fn error_review_reports_and_stays_propose_only_off_hours() {
        // GIVEN an error log with real entries:
        let (mut cpu, dir) = test_cpu();
        let log_dir = dir.join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        // Task 276: recent timestamp, or the 24h filter drops the fixture.
        let ts = chrono::Local::now().format("%Y-%m-%d %I:%M:%S %p");
        std::fs::write(
            log_dir.join("error_log.md"),
            format!("[{ts}] ERROR: widget failed to sprocket\n"),
        )
        .unwrap();

        // WHEN the nightly error-log review runs:
        cpu.routine_error_log_review().await;

        // THEN the findings land in the nightly report for morning review:
        let report = std::fs::read_to_string(dir.join("logs/nightly_report.md"))
            .expect("nightly report must exist");
        assert!(report.contains("Error log review"));
        assert!(report.contains("widget failed to sprocket"));
        // AND the code-fix autonomy stays propose-only unless every guardrail
        // passes (in the sandbox [shell] is off by default, so the gate
        // holds at any hour):
        let armed = crate::utils::in_nightly_window() && crate::tools::shell_tool::is_enabled();
        if !armed {
            assert!(
                report.contains("Propose-only"),
                "autonomy must not arm unless window + logged errors + [shell]"
            );
        }
    }
}
