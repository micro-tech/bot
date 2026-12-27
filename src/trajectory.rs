//! ATIF trajectory export (task 482): `trajectory.json` in the Agent
//! Trajectory Interchange Format, `ATIF-v1.8` (Harbor RFC 0001).
//!
//! Perf contract — off the hot path by construction:
//! - Nothing here hooks chat turns, tool dispatch, or the runtime loop.
//!   Export happens only when an operator or caller explicitly asks
//!   (`helix export-trajectory`, [`spawn_snapshot_export`], or
//!   [`export_async`]).
//! - The async entry points do all reading, building, serializing, and
//!   file I/O inside `tokio::task::spawn_blocking`, so the caller's
//!   task only pays for one spawn. No locks are held across the export:
//!   chat history and the sub-agent registry are cloned out through
//!   their existing snapshot APIs, and the exec log is read from disk
//!   (tail-bounded by `exec_log::read_records`).
//! - No new dependencies, no framework: plain serde structs.
//!
//! Sources, and what each can honestly supply:
//! - `chat_history` turns: user/agent message pairs (no timestamps, no
//!   per-turn token usage is persisted, so none is invented).
//! - `exec_log` records: metadata only by that log's policy — tool
//!   names, arg KEYS, outcomes, durations, result byte counts. Tool
//!   `arguments` therefore carry `arg_keys` only and observations carry
//!   the outcome summary, never arg values or result bodies.
//! - `subagent_registry` snapshot: embedded `subagent_trajectories`,
//!   one per record, referenced from the spawn step's observation.
//! - `agents::runtime_trace::RuntimeTrace`: the rich in-memory form
//!   (prompts, responses, tool args/results) when a caller has one.
//!
//! Determinism: builders sort registry/tool-definition inputs, step ids
//! are renumbered sequentially from 1, `extra` maps are `BTreeMap`s,
//! and [`AtifTrajectory::to_json_string`] canonicalizes object key
//! order recursively before pretty-printing. The same inputs always
//! produce byte-identical output (ids/timestamps come from the inputs,
//! never from the clock, unless a caller supplies fresh ones in
//! [`ExportMeta`]).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// ATIF schema version written to every trajectory.
pub const SCHEMA_VERSION: &str = "ATIF-v1.8";
/// Conventional file name for an exported trajectory.
pub const DEFAULT_FILE_NAME: &str = "trajectory.json";

/// Custom metadata object (`extra` fields). `BTreeMap` so key order
/// is deterministic without relying on serde_json feature flags.
pub type Extra = BTreeMap<String, Value>;

fn extra_is_empty(e: &Extra) -> bool {
    e.is_empty()
}

/// Root trajectory document. Field order follows RFC 0001; undeclared
/// fields are rejected by ATIF validators, so custom data belongs in
/// `extra`, never as new root keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifTrajectory {
    pub schema_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory_id: Option<String>,
    pub agent: AtifAgent,
    pub steps: Vec<AtifStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_metrics: Option<FinalMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continued_trajectory_ref: Option<String>,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagent_trajectories: Vec<AtifTrajectory>,
}

/// `agent` object: who produced the trajectory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifAgent {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// OpenAI-style function definitions (`type` + `function`), the
    /// same shape `tools::tool_definitions` already produces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_definitions: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
}

/// Step originator. Serialized exactly as ATIF requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepSource {
    System,
    User,
    Agent,
}

/// One interaction turn. `step_id` is assigned by
/// [`AtifTrajectory::finalize`] (sequential from 1); builders leave 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtifStep {
    pub step_id: u64,
    /// ISO 8601, when the source recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    pub source: StepSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<Value>,
    /// Required by ATIF; may be empty (e.g. a pure tool-call step).
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<Observation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<StepMetrics>,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
    /// LLM inferences this step represents: 1 = one call, 0 =
    /// deterministic dispatch (then metrics/reasoning must be absent),
    /// absent = not tracked by the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_call_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_copied_context: Option<bool>,
}

impl AtifStep {
    pub fn new(source: StepSource, message: impl Into<String>) -> Self {
        Self {
            step_id: 0,
            timestamp: None,
            source,
            model_name: None,
            reasoning_effort: None,
            message: message.into(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            observation: None,
            metrics: None,
            extra: Extra::new(),
            llm_call_count: None,
            is_copied_context: None,
        }
    }

    pub fn system(message: impl Into<String>) -> Self {
        Self::new(StepSource::System, message)
    }

    pub fn user(message: impl Into<String>) -> Self {
        Self::new(StepSource::User, message)
    }

    pub fn agent(message: impl Into<String>) -> Self {
        Self::new(StepSource::Agent, message)
    }

    pub fn with_timestamp_ms(mut self, ts_ms: u64) -> Self {
        self.timestamp = Some(iso8601_from_ms(ts_ms));
        self
    }

    pub fn with_metrics(mut self, metrics: StepMetrics) -> Self {
        self.metrics = Some(metrics);
        self
    }

    pub fn with_llm_call_count(mut self, count: u64) -> Self {
        self.llm_call_count = Some(count);
        self
    }
}

/// One tool invocation issued by an agent step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool_call_id: String,
    pub function_name: String,
    /// Must be a JSON object (possibly empty). Non-object inputs are
    /// wrapped by [`ToolCall::new`] so output always validates.
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
}

impl ToolCall {
    pub fn new(
        tool_call_id: impl Into<String>,
        function_name: impl Into<String>,
        arguments: Value,
    ) -> Self {
        let arguments = if arguments.is_object() {
            arguments
        } else if arguments.is_null() {
            Value::Object(serde_json::Map::new())
        } else {
            serde_json::json!({ "value": arguments })
        };
        Self {
            tool_call_id: tool_call_id.into(),
            function_name: function_name.into(),
            arguments,
            extra: Extra::new(),
        }
    }
}

/// Environment feedback attached to a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    pub results: Vec<ObservationResult>,
}

/// One observation result, paired to its tool call by
/// `source_call_id` when it answers one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagent_trajectory_ref: Vec<SubagentTrajectoryRef>,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
}

impl ObservationResult {
    pub fn text(source_call_id: Option<String>, content: impl Into<String>) -> Self {
        Self {
            source_call_id,
            content: Some(content.into()),
            subagent_trajectory_ref: Vec::new(),
            extra: Extra::new(),
        }
    }
}

/// Reference to a delegated sub-agent trajectory. At least one of
/// `trajectory_id` (embedded form) or `trajectory_path` (file form)
/// must be set; `session_id` is informational only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentTrajectoryRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
}

/// Per-step LLM metrics. All fields optional; `cached_tokens` is a
/// subset of `prompt_tokens`, per the RFC accounting rules.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
}

impl StepMetrics {
    pub fn from_usage(prompt_tokens: u64, completion_tokens: u64, cost_usd: Option<f64>) -> Self {
        Self {
            prompt_tokens: Some(prompt_tokens),
            completion_tokens: Some(completion_tokens),
            cached_tokens: None,
            cost_usd,
            extra: Extra::new(),
        }
    }
}

/// Aggregate metrics. ATIF has no root `llm_call_count` field, so the
/// summed count rides in `extra.llm_call_count` (with
/// `extra.llm_call_count_complete` saying whether every agent step
/// reported one) — putting it at the top level would fail validation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FinalMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "extra_is_empty")]
    pub extra: Extra,
}

/// Caller-supplied identity for an export. Defaults name Helix and
/// this crate version; ids are `None` unless the caller supplies
/// stable ones (snapshot export generates fresh UUIDs — that is the
/// one non-deterministic input, and it is explicit).
#[derive(Debug, Clone)]
pub struct ExportMeta {
    pub agent_name: String,
    pub agent_version: String,
    pub model_name: Option<String>,
    pub tool_definitions: Option<Vec<Value>>,
    pub session_id: Option<String>,
    pub trajectory_id: Option<String>,
    pub system_prompt: Option<String>,
    pub notes: Option<String>,
    pub extra: Extra,
}

impl Default for ExportMeta {
    fn default() -> Self {
        Self {
            agent_name: "helix".to_string(),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            model_name: None,
            tool_definitions: None,
            session_id: None,
            trajectory_id: None,
            system_prompt: None,
            notes: None,
            extra: Extra::new(),
        }
    }
}

impl ExportMeta {
    fn agent(&self) -> AtifAgent {
        AtifAgent {
            name: self.agent_name.clone(),
            version: self.agent_version.clone(),
            model_name: self.model_name.clone(),
            tool_definitions: self.tool_definitions.clone(),
            extra: Extra::new(),
        }
    }
}

/// ISO 8601 UTC timestamp from unix milliseconds. Out-of-range values
/// fall back to the epoch rather than failing an export.
pub fn iso8601_from_ms(ts_ms: u64) -> String {
    let secs = i64::try_from(ts_ms / 1000).unwrap_or(i64::MAX);
    let nanos = ((ts_ms % 1000) * 1_000_000) as u32;
    chrono::DateTime::from_timestamp(secs, nanos)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Embedded-trajectory id for a registry/exec-log sub-agent id.
pub fn subagent_trajectory_id(subagent_id: &str) -> String {
    format!("subagent-{subagent_id}")
}

impl AtifTrajectory {
    /// Assemble and finalize: renumber steps, fill/dedupe embedded
    /// sub-agent ids, compute `final_metrics` from step metrics.
    pub fn new(meta: &ExportMeta, steps: Vec<AtifStep>) -> Self {
        let mut traj = Self {
            schema_version: SCHEMA_VERSION.to_string(),
            session_id: meta.session_id.clone(),
            trajectory_id: meta.trajectory_id.clone(),
            agent: meta.agent(),
            steps,
            notes: meta.notes.clone(),
            final_metrics: None,
            continued_trajectory_ref: None,
            extra: meta.extra.clone(),
            subagent_trajectories: Vec::new(),
        };
        traj.finalize();
        traj
    }

    /// Renumber steps sequentially from 1 (recursing into embedded
    /// sub-agents), guarantee embedded ids exist and are unique, and
    /// recompute `final_metrics`. Idempotent.
    pub fn finalize(&mut self) {
        for (i, step) in self.steps.iter_mut().enumerate() {
            step.step_id = i as u64 + 1;
        }
        let mut seen: HashSet<String> = HashSet::new();
        for (i, sub) in self.subagent_trajectories.iter_mut().enumerate() {
            let base = sub
                .trajectory_id
                .clone()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("subagent-{}", i + 1));
            let mut id = base.clone();
            let mut suffix = 2u32;
            while !seen.insert(id.clone()) {
                id = format!("{base}-{suffix}");
                suffix += 1;
            }
            sub.trajectory_id = Some(id);
            sub.finalize();
        }
        self.final_metrics = Some(compute_final_metrics(&self.steps));
    }

    /// Record aggregate-only usage (a source that metered the whole
    /// run but not per-step). Marks `extra.aggregate_only` so
    /// [`Self::validate`] does not demand step sums match.
    pub fn set_final_usage(
        &mut self,
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: Option<u64>,
        cost_usd: Option<f64>,
        llm_call_count: u64,
    ) {
        let fm = self.final_metrics.get_or_insert_with(Default::default);
        fm.total_prompt_tokens = Some(prompt_tokens);
        fm.total_completion_tokens = Some(completion_tokens);
        fm.total_cached_tokens = cached_tokens;
        fm.total_cost_usd = cost_usd;
        fm.total_steps = Some(self.steps.len() as u64);
        fm.extra
            .insert("llm_call_count".to_string(), Value::from(llm_call_count));
        fm.extra
            .insert("llm_call_count_complete".to_string(), Value::from(true));
        fm.extra
            .insert("aggregate_only".to_string(), Value::from(true));
    }

    /// Structural validation mirroring the RFC rules a consumer
    /// checks: schema tag, agent identity, sequential step ids,
    /// object tool arguments, observation references resolving to a
    /// tool call in the same step, `llm_call_count: 0` hygiene,
    /// embedded sub-agent id presence/uniqueness, resolvable
    /// sub-agent refs, and final-metric sums. Returns every problem
    /// found (empty = valid); never panics on bad input.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        self.validate_into("trajectory", &mut errors);
        errors
    }

    fn validate_into(&self, where_: &str, errors: &mut Vec<String>) {
        if self.schema_version != SCHEMA_VERSION {
            errors.push(format!(
                "{where_}: schema_version {:?} is not {SCHEMA_VERSION}",
                self.schema_version
            ));
        }
        if self.agent.name.trim().is_empty() {
            errors.push(format!("{where_}: agent.name is empty"));
        }
        if self.agent.version.trim().is_empty() {
            errors.push(format!("{where_}: agent.version is empty"));
        }
        let embedded_ids: HashSet<&str> = self
            .subagent_trajectories
            .iter()
            .filter_map(|s| s.trajectory_id.as_deref())
            .collect();
        for (i, step) in self.steps.iter().enumerate() {
            let at = format!("{where_} step {}", i + 1);
            if step.step_id != i as u64 + 1 {
                errors.push(format!(
                    "{at}: step_id {} breaks the sequence from 1",
                    step.step_id
                ));
            }
            if step.llm_call_count == Some(0)
                && (step.metrics.is_some() || step.reasoning_content.is_some())
            {
                errors.push(format!(
                    "{at}: llm_call_count 0 must not carry metrics or reasoning_content"
                ));
            }
            let call_ids: HashSet<&str> = step
                .tool_calls
                .iter()
                .map(|c| c.tool_call_id.as_str())
                .collect();
            for call in &step.tool_calls {
                if !call.arguments.is_object() {
                    errors.push(format!(
                        "{at}: tool call {} arguments is not an object",
                        call.tool_call_id
                    ));
                }
            }
            if let Some(obs) = &step.observation {
                for result in &obs.results {
                    if let Some(id) = &result.source_call_id
                        && !call_ids.contains(id.as_str())
                    {
                        errors.push(format!(
                            "{at}: observation source_call_id {id} matches no tool call in the step"
                        ));
                    }
                    for r in &result.subagent_trajectory_ref {
                        match (&r.trajectory_id, &r.trajectory_path) {
                            (None, None) => errors.push(format!(
                                "{at}: subagent ref sets neither trajectory_id nor trajectory_path"
                            )),
                            (Some(id), _) if !embedded_ids.contains(id.as_str()) => {
                                errors.push(format!(
                                    "{at}: subagent ref trajectory_id {id} has no embedded trajectory"
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for (i, sub) in self.subagent_trajectories.iter().enumerate() {
            match sub.trajectory_id.as_deref() {
                None | Some("") => errors.push(format!(
                    "{where_}: embedded subagent {} has no trajectory_id",
                    i + 1
                )),
                Some(id) if !seen.insert(id) => {
                    errors.push(format!("{where_}: duplicate embedded trajectory_id {id}"))
                }
                _ => {}
            }
            sub.validate_into(&format!("{where_} subagent {}", i + 1), errors);
        }
        if let Some(fm) = &self.final_metrics {
            let aggregate_only = fm
                .extra
                .get("aggregate_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !aggregate_only {
                let want = compute_final_metrics(&self.steps);
                if fm.total_prompt_tokens != want.total_prompt_tokens
                    || fm.total_completion_tokens != want.total_completion_tokens
                    || fm.total_cached_tokens != want.total_cached_tokens
                    || fm.total_cost_usd != want.total_cost_usd
                {
                    errors.push(format!(
                        "{where_}: final_metrics totals do not match step metrics sums"
                    ));
                }
            }
            if let Some(total) = fm.total_steps
                && total != self.steps.len() as u64
            {
                errors.push(format!(
                    "{where_}: final_metrics.total_steps {total} != {} steps",
                    self.steps.len()
                ));
            }
        }
    }

    /// Deterministic pretty JSON: object keys sorted recursively,
    /// two-space indent, trailing newline. Same trajectory in, same
    /// bytes out, regardless of how its `Value`s were constructed.
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        let value = canonicalize(serde_json::to_value(self)?);
        let mut out = serde_json::to_string_pretty(&value)?;
        out.push('\n');
        Ok(out)
    }

    /// Write atomically: serialize to a sibling temp file, flush,
    /// rename over the target. A crash mid-export leaves either the
    /// old file or nothing, never a torn `trajectory.json`.
    pub fn write_atomic(&self, path: &Path) -> std::io::Result<()> {
        let json = self
            .to_json_string()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
        let write = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_data()?;
            std::fs::rename(&tmp, path)
        })();
        if write.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        write
    }
}

/// Sum step metrics into final metrics. Token/cost totals stay
/// `None` when no step reported them (unknown is not zero); the
/// llm-call sum counts only steps that reported a count, with
/// `llm_call_count_complete` flagging full coverage.
fn compute_final_metrics(steps: &[AtifStep]) -> FinalMetrics {
    let mut prompt: Option<u64> = None;
    let mut completion: Option<u64> = None;
    let mut cached: Option<u64> = None;
    let mut cost: Option<f64> = None;
    let mut llm_calls: u64 = 0;
    let mut llm_tracked: u64 = 0;
    let mut agent_steps: u64 = 0;
    for step in steps {
        if step.source == StepSource::Agent {
            agent_steps += 1;
            if let Some(n) = step.llm_call_count {
                llm_calls += n;
                llm_tracked += 1;
            }
        }
        if let Some(m) = &step.metrics {
            if let Some(v) = m.prompt_tokens {
                prompt = Some(prompt.unwrap_or(0).saturating_add(v));
            }
            if let Some(v) = m.completion_tokens {
                completion = Some(completion.unwrap_or(0).saturating_add(v));
            }
            if let Some(v) = m.cached_tokens {
                cached = Some(cached.unwrap_or(0).saturating_add(v));
            }
            if let Some(v) = m.cost_usd
                && v.is_finite()
            {
                cost = Some(cost.unwrap_or(0.0) + v);
            }
        }
    }
    let mut extra = Extra::new();
    extra.insert("llm_call_count".to_string(), Value::from(llm_calls));
    extra.insert(
        "llm_call_count_complete".to_string(),
        Value::from(llm_tracked == agent_steps),
    );
    FinalMetrics {
        total_prompt_tokens: prompt,
        total_completion_tokens: completion,
        total_cached_tokens: cached,
        total_cost_usd: cost,
        total_steps: Some(steps.len() as u64),
        extra,
    }
}

/// Recursively sort JSON object keys (arrays keep their order — step
/// and tool-call order is meaning, not noise).
fn canonicalize(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = serde_json::Map::new();
            for (k, v) in entries {
                out.insert(k, canonicalize(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize).collect()),
        other => other,
    }
}

// ── Builders from existing Helix sources ────────────────────────────

fn system_step(meta: &ExportMeta) -> Option<AtifStep> {
    meta.system_prompt
        .as_ref()
        .filter(|p| !p.is_empty())
        .map(|p| AtifStep::system(p.clone()))
}

/// Chat-history turns as user/agent step pairs. The failed-turn
/// marker stays as the agent message (it is what history recorded);
/// no timestamps or usage exist for these turns, so none are claimed.
pub fn steps_from_chat_turns(turns: &[crate::chat_history::ChatTurn]) -> Vec<AtifStep> {
    let mut steps = Vec::with_capacity(turns.len() * 2);
    for turn in turns {
        steps.push(AtifStep::user(turn.user.clone()));
        let mut agent = AtifStep::agent(turn.assistant.clone());
        agent
            .extra
            .insert("helix_source".to_string(), Value::from("chat_history"));
        steps.push(agent);
    }
    steps
}

/// One embedded trajectory per registry record, sorted by start time
/// then id so output does not depend on registry iteration order.
/// The record only persists a 120-char task summary and lifecycle
/// status, so the embedded steps say exactly that and no more.
pub fn subagent_trajectories_from_registry(
    records: &[crate::agents::subagent_registry::SubagentRecord],
    meta: &ExportMeta,
) -> Vec<AtifTrajectory> {
    let mut sorted: Vec<_> = records.iter().collect();
    sorted.sort_by(|a, b| {
        a.started_at_ms
            .cmp(&b.started_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    sorted
        .into_iter()
        .map(|r| {
            let mut user =
                AtifStep::user(r.task_summary.clone()).with_timestamp_ms(r.started_at_ms);
            user.extra.insert(
                "task_summary_truncated_to_120_chars".to_string(),
                Value::from(true),
            );
            let mut agent = AtifStep::agent(format!(
                "sub-agent {} finished with status {}",
                r.id,
                r.status.as_str()
            ));
            if let Some(finished) = r.finished_at_ms {
                agent = agent.with_timestamp_ms(finished);
            }
            let mut extra = Extra::new();
            extra.insert("helix_source".to_string(), Value::from("subagent_registry"));
            extra.insert("subagent_id".to_string(), Value::from(r.id.clone()));
            extra.insert("backend".to_string(), Value::from(r.backend.clone()));
            extra.insert("role_hint".to_string(), Value::from(r.role_hint.clone()));
            extra.insert("status".to_string(), Value::from(r.status.as_str()));
            let sub_meta = ExportMeta {
                agent_name: format!("{}-subagent", meta.agent_name),
                agent_version: meta.agent_version.clone(),
                model_name: None,
                tool_definitions: None,
                session_id: meta.session_id.clone(),
                trajectory_id: Some(subagent_trajectory_id(&r.id)),
                system_prompt: None,
                notes: None,
                extra,
            };
            AtifTrajectory::new(&sub_meta, vec![user, agent])
        })
        .collect()
}

/// Exec-log records as steps, in recorded order. Tool finishes are
/// paired onto their start step's observation; unpaired finishes and
/// sub-agent finishes become system steps with an observation (their
/// call id rides in `extra`, since an unmatched `source_call_id`
/// would fail ATIF reference validation). Sub-agent spawns reference
/// the embedded trajectory for that id — callers embedding registry
/// trajectories get resolution; a spawn whose record was pruned from
/// the registry gets a synthesized embedded trajectory so the
/// reference still resolves (see [`build_snapshot_from`]).
pub fn steps_from_exec_records(
    records: &[crate::exec_log::ExecRecord],
    meta: &ExportMeta,
) -> Vec<AtifStep> {
    use crate::exec_log::ExecEventKind as Kind;
    let finishes: HashMap<&str, &crate::exec_log::ExecRecord> = records
        .iter()
        .filter(|r| r.kind == Kind::ToolCallFinished)
        .filter_map(|r| r.call_id.as_deref().map(|id| (id, r)))
        .collect();
    let sub_status: HashMap<&str, &str> = records
        .iter()
        .filter(|r| r.kind == Kind::SubagentFinished)
        .filter_map(|r| {
            r.subagent_id
                .as_deref()
                .map(|id| (id, r.status.as_deref().unwrap_or("finished")))
        })
        .collect();
    let spawned: HashSet<&str> = records
        .iter()
        .filter(|r| r.kind == Kind::SubagentSpawned)
        .filter_map(|r| r.subagent_id.as_deref())
        .collect();
    // Precomputed so pairing stays O(n) over a full exec-log tail.
    let started_calls: HashSet<&str> = records
        .iter()
        .filter(|r| r.kind == Kind::ToolCallStarted)
        .filter_map(|r| r.call_id.as_deref())
        .collect();

    let mut steps = Vec::new();
    for rec in records {
        let mut step = match rec.kind {
            Kind::RunStarted => {
                let mut s = AtifStep::system(format!(
                    "run started (source: {})",
                    rec.source.as_deref().unwrap_or("unknown")
                ));
                if let Some(n) = rec.steps {
                    s.extra.insert("max_steps".to_string(), Value::from(n));
                }
                s
            }
            Kind::RunFinished => AtifStep::system(format!(
                "run finished (outcome: {})",
                rec.outcome.as_deref().unwrap_or("unknown")
            )),
            Kind::Step => {
                let mut s = AtifStep::agent(rec.label.clone().unwrap_or_default());
                if let Some(n) = rec.step {
                    s.extra.insert("runtime_step".to_string(), Value::from(n));
                }
                s
            }
            Kind::ToolCallStarted => {
                let tool = rec.tool.clone().unwrap_or_else(|| "unknown".to_string());
                let call_id = rec
                    .call_id
                    .clone()
                    .unwrap_or_else(|| format!("call-{}-{}", rec.ts_ms, rec.seq));
                let mut call = ToolCall::new(
                    call_id.clone(),
                    tool.clone(),
                    serde_json::json!({ "arg_keys": rec.arg_keys }),
                );
                call.extra
                    .insert("arg_values_recorded".to_string(), Value::from(false));
                let mut s = AtifStep::agent(format!("tool call: {tool}"));
                s.tool_calls.push(call);
                let result = match finishes.get(call_id.as_str()) {
                    Some(fin) => {
                        let mut r = ObservationResult::text(
                            Some(call_id),
                            format!(
                                "outcome={} duration_ms={} result_bytes={}",
                                fin.outcome.as_deref().unwrap_or("unknown"),
                                fin.duration_ms
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "unknown".to_string()),
                                fin.result_bytes
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "unknown".to_string()),
                            ),
                        );
                        if let Some(o) = &fin.outcome {
                            r.extra
                                .insert("outcome".to_string(), Value::from(o.clone()));
                        }
                        if let Some(d) = fin.duration_ms {
                            r.extra.insert("duration_ms".to_string(), Value::from(d));
                        }
                        if let Some(b) = fin.result_bytes {
                            r.extra
                                .insert("result_bytes".to_string(), Value::from(b as u64));
                        }
                        r.extra
                            .insert("result_body_recorded".to_string(), Value::from(false));
                        r
                    }
                    None => {
                        let mut r = ObservationResult::text(
                            Some(call_id),
                            "unfinished: no tool_call_finished record",
                        );
                        r.extra.insert("dangling".to_string(), Value::from(true));
                        r
                    }
                };
                s.observation = Some(Observation {
                    results: vec![result],
                });
                s
            }
            Kind::ToolCallFinished => {
                // Paired finishes already landed on their start step.
                if rec
                    .call_id
                    .as_deref()
                    .is_some_and(|id| started_calls.contains(id))
                {
                    continue;
                }
                let mut s = AtifStep::system(format!(
                    "tool call finished (tool: {}, outcome: {})",
                    rec.tool.as_deref().unwrap_or("unknown"),
                    rec.outcome.as_deref().unwrap_or("unknown")
                ));
                let mut r = ObservationResult::text(
                    None,
                    format!(
                        "outcome={} duration_ms={} result_bytes={}",
                        rec.outcome.as_deref().unwrap_or("unknown"),
                        rec.duration_ms
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "unknown".to_string()),
                        rec.result_bytes
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "unknown".to_string()),
                    ),
                );
                if let Some(id) = &rec.call_id {
                    r.extra
                        .insert("call_id".to_string(), Value::from(id.clone()));
                }
                s.observation = Some(Observation { results: vec![r] });
                s
            }
            Kind::SubagentSpawned => {
                let id = rec.subagent_id.clone().unwrap_or_default();
                let call_id = format!("spawn-{id}");
                let call = ToolCall::new(
                    call_id.clone(),
                    "spawn_subagent",
                    serde_json::json!({
                        "backend": rec.backend,
                        "role_hint": rec.role_hint,
                        "task_summary": rec.task_summary,
                    }),
                );
                let mut s = AtifStep::agent(format!("spawn sub-agent {id}"));
                s.tool_calls.push(call);
                let status = sub_status.get(id.as_str()).copied().unwrap_or("working");
                let mut r = ObservationResult::text(
                    Some(call_id),
                    format!("sub-agent {id} status: {status}"),
                );
                r.subagent_trajectory_ref.push(SubagentTrajectoryRef {
                    trajectory_id: Some(subagent_trajectory_id(&id)),
                    trajectory_path: None,
                    session_id: meta.session_id.clone(),
                    extra: Extra::new(),
                });
                s.observation = Some(Observation { results: vec![r] });
                s
            }
            Kind::SubagentFinished => {
                if rec
                    .subagent_id
                    .as_deref()
                    .is_some_and(|id| spawned.contains(id))
                {
                    continue; // already on the spawn step
                }
                AtifStep::system(format!(
                    "sub-agent {} finished (status: {})",
                    rec.subagent_id.as_deref().unwrap_or("unknown"),
                    rec.status.as_deref().unwrap_or("unknown")
                ))
            }
            Kind::Unknown => AtifStep::system("unknown exec-log record kind"),
        };
        step = step.with_timestamp_ms(rec.ts_ms);
        step.extra
            .insert("helix_source".to_string(), Value::from("exec_log"));
        if let Some(run_id) = &rec.run_id {
            step.extra
                .insert("run_id".to_string(), Value::from(run_id.clone()));
        }
        steps.push(step);
    }
    steps
}

/// Rich in-memory runtime trace as steps: prompt becomes a user step,
/// each runtime step an agent step carrying its response, tool call
/// (real arguments — this source has them), and observation.
pub fn steps_from_runtime_trace(
    trace: &crate::agents::runtime_trace::RuntimeTrace,
) -> Vec<AtifStep> {
    let mut steps = Vec::new();
    for rs in &trace.steps {
        if let Some(prompt) = &rs.llm_prompt
            && !prompt.is_empty()
        {
            steps.push(AtifStep::user(prompt.clone()));
        }
        let mut step = AtifStep::agent(rs.llm_response.clone().unwrap_or_default());
        if rs.llm_response.is_some() {
            step.llm_call_count = Some(1);
        }
        if let Some(tool) = &rs.tool_name {
            let call_id = format!("call-{}", rs.step_number);
            step.tool_calls.push(ToolCall::new(
                call_id.clone(),
                tool.clone(),
                rs.tool_args.clone().unwrap_or(Value::Null),
            ));
            if let Some(result) = &rs.tool_result {
                let content = match result {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                step.observation = Some(Observation {
                    results: vec![ObservationResult::text(Some(call_id), content)],
                });
            }
        }
        if let Some(note) = &rs.state_note {
            step.extra
                .insert("state_note".to_string(), Value::from(note.clone()));
        }
        if let Some(err) = &rs.error {
            step.extra
                .insert("error".to_string(), Value::from(err.clone()));
        }
        if rs.halted {
            step.extra.insert("halted".to_string(), Value::from(true));
        }
        step.extra
            .insert("runtime_step".to_string(), Value::from(rs.step_number));
        steps.push(step);
    }
    steps
}

/// Assemble a snapshot trajectory from already-collected sources.
/// Pure and deterministic: chat turns first (they carry no
/// timestamps to interleave by), then exec-log steps in recorded
/// order; the ordering caveat is stated in `notes` rather than
/// faked. Embedded sub-agents come from the registry, plus a
/// synthesized stub for any spawn the registry has pruned, so every
/// spawn reference resolves.
pub fn build_snapshot_from(
    meta: &ExportMeta,
    turns: &[crate::chat_history::ChatTurn],
    records: &[crate::exec_log::ExecRecord],
    registry: &[crate::agents::subagent_registry::SubagentRecord],
) -> AtifTrajectory {
    let mut steps = Vec::new();
    if let Some(s) = system_step(meta) {
        steps.push(s);
    }
    steps.extend(steps_from_chat_turns(turns));
    steps.extend(steps_from_exec_records(records, meta));

    let mut subagents = subagent_trajectories_from_registry(registry, meta);
    let known: HashSet<String> = subagents
        .iter()
        .filter_map(|s| s.trajectory_id.clone())
        .collect();
    for rec in records {
        if rec.kind != crate::exec_log::ExecEventKind::SubagentSpawned {
            continue;
        }
        let Some(id) = rec.subagent_id.as_deref() else {
            continue;
        };
        if known.contains(&subagent_trajectory_id(id)) {
            continue;
        }
        let mut extra = Extra::new();
        extra.insert("helix_source".to_string(), Value::from("exec_log"));
        extra.insert("subagent_id".to_string(), Value::from(id));
        extra.insert("registry_record_pruned".to_string(), Value::from(true));
        if let Some(b) = &rec.backend {
            extra.insert("backend".to_string(), Value::from(b.clone()));
        }
        if let Some(r) = &rec.role_hint {
            extra.insert("role_hint".to_string(), Value::from(r.clone()));
        }
        let sub_meta = ExportMeta {
            agent_name: format!("{}-subagent", meta.agent_name),
            agent_version: meta.agent_version.clone(),
            model_name: None,
            tool_definitions: None,
            session_id: meta.session_id.clone(),
            trajectory_id: Some(subagent_trajectory_id(id)),
            system_prompt: None,
            notes: None,
            extra,
        };
        let user = AtifStep::user(rec.task_summary.clone().unwrap_or_default())
            .with_timestamp_ms(rec.ts_ms);
        subagents.push(AtifTrajectory::new(&sub_meta, vec![user]));
    }
    subagents.sort_by(|a, b| a.trajectory_id.cmp(&b.trajectory_id));

    let mut meta = meta.clone();
    if meta.notes.is_none() {
        meta.notes = Some(
            "Helix snapshot export: chat-history turns first (no timestamps recorded), \
             then exec-log metadata steps in recorded order. Exec-log tool arguments \
             carry arg keys only and observations carry outcome summaries, per the \
             exec-log metadata-only policy."
                .to_string(),
        );
    }
    let mut traj = AtifTrajectory::new(&meta, steps);
    traj.subagent_trajectories = subagents;
    traj.finalize();
    traj
}

/// Tool definitions for `agent.tool_definitions`, sorted by function
/// name for determinism. Reads the cached registry list; building it
/// on a cold cache is export-time work, never hot-path work.
pub fn sorted_tool_definitions() -> Vec<Value> {
    let mut defs = crate::tools::tool_definitions()
        .as_array()
        .cloned()
        .unwrap_or_default();
    defs.sort_by(|a, b| tool_def_name(a).cmp(tool_def_name(b)));
    defs
}

fn tool_def_name(def: &Value) -> &str {
    def.get("function")
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Collect the live sources and build a snapshot. Blocking (disk
/// read); call through [`spawn_snapshot_export`] from async code.
/// Fresh session/trajectory UUIDs are filled in when the caller did
/// not supply stable ids.
pub fn build_snapshot(meta: &ExportMeta, include_tools: bool) -> AtifTrajectory {
    let mut meta = meta.clone();
    if meta.session_id.is_none() {
        meta.session_id = Some(uuid::Uuid::new_v4().to_string());
    }
    if meta.trajectory_id.is_none() {
        meta.trajectory_id = Some(format!("traj-{}", uuid::Uuid::new_v4()));
    }
    if include_tools && meta.tool_definitions.is_none() {
        meta.tool_definitions = Some(sorted_tool_definitions());
    }
    let turns = crate::chat_history::recent_turns();
    let records = crate::exec_log::current_log_path()
        .map(|p| crate::exec_log::read_records(&p).records)
        .unwrap_or_default();
    let registry = crate::agents::subagent_registry::snapshot();
    build_snapshot_from(&meta, &turns, &records, &registry)
}

/// Export a built trajectory off the async runtime's worker threads.
pub async fn export_async(path: PathBuf, traj: AtifTrajectory) -> std::io::Result<PathBuf> {
    tokio::task::spawn_blocking(move || {
        traj.write_atomic(&path)?;
        Ok(path)
    })
    .await
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Interrupted, e))?
}

/// Fire-and-forget snapshot export: the caller pays one `tokio::spawn`;
/// collection, building, serialization, and I/O all run in
/// `spawn_blocking`. Failures are logged, never propagated into the
/// caller's path. Returns the join handle for callers that do want
/// to await completion (the CLI does).
pub fn spawn_snapshot_export(
    path: PathBuf,
    meta: ExportMeta,
    include_tools: bool,
) -> tokio::task::JoinHandle<std::io::Result<PathBuf>> {
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            let traj = build_snapshot(&meta, include_tools);
            traj.write_atomic(&path)?;
            Ok::<PathBuf, std::io::Error>(path)
        })
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Interrupted, e))?;
        if let Err(e) = &result {
            log::warn!("trajectory export failed: {e}");
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::subagent_registry::{SubagentRecord, SubagentStatus};
    use crate::chat_history::ChatTurn;
    use crate::exec_log::{ExecEventKind, ExecRecord};

    fn meta() -> ExportMeta {
        ExportMeta {
            model_name: Some("test-model".to_string()),
            session_id: Some("session-1".to_string()),
            trajectory_id: Some("traj-1".to_string()),
            system_prompt: Some("you are helix".to_string()),
            ..ExportMeta::default()
        }
    }

    fn record(kind: ExecEventKind, ts_ms: u64) -> ExecRecord {
        // ExecRecord fields are pub; build via serde to avoid coupling
        // to its private constructor.
        let v = serde_json::json!({
            "v": 1, "ts_ms": ts_ms, "seq": ts_ms, "pid": 1,
            "kind": serde_json::to_value(kind).unwrap(),
        });
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn chat_turns_become_sequential_user_agent_steps() {
        let turns = vec![
            ChatTurn {
                user: "hi".to_string(),
                assistant: "hello".to_string(),
            },
            ChatTurn {
                user: "again".to_string(),
                assistant: "sure".to_string(),
            },
        ];
        let mut steps = vec![system_step(&meta()).unwrap()];
        steps.extend(steps_from_chat_turns(&turns));
        let traj = AtifTrajectory::new(&meta(), steps);
        assert_eq!(traj.schema_version, "ATIF-v1.8");
        assert_eq!(traj.agent.name, "helix");
        assert_eq!(traj.agent.model_name.as_deref(), Some("test-model"));
        let ids: Vec<u64> = traj.steps.iter().map(|s| s.step_id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
        assert_eq!(traj.steps[0].source, StepSource::System);
        assert_eq!(traj.steps[1].source, StepSource::User);
        assert_eq!(traj.steps[2].source, StepSource::Agent);
        assert_eq!(traj.final_metrics.as_ref().unwrap().total_steps, Some(5));
        assert!(traj.validate().is_empty(), "{:?}", traj.validate());
    }

    #[test]
    fn metrics_sum_into_final_metrics_with_llm_call_count() {
        let mut a = AtifStep::agent("one").with_llm_call_count(1);
        a.metrics = Some(StepMetrics {
            prompt_tokens: Some(100),
            completion_tokens: Some(20),
            cached_tokens: Some(40),
            cost_usd: Some(0.001),
            extra: Extra::new(),
        });
        let mut b = AtifStep::agent("two").with_llm_call_count(2);
        b.metrics = Some(StepMetrics::from_usage(50, 10, Some(0.0005)));
        let traj = AtifTrajectory::new(&meta(), vec![AtifStep::user("go"), a, b]);
        let fm = traj.final_metrics.as_ref().unwrap();
        assert_eq!(fm.total_prompt_tokens, Some(150));
        assert_eq!(fm.total_completion_tokens, Some(30));
        assert_eq!(fm.total_cached_tokens, Some(40));
        assert_eq!(fm.total_cost_usd, Some(0.0015));
        assert_eq!(fm.extra["llm_call_count"], Value::from(3));
        assert_eq!(fm.extra["llm_call_count_complete"], Value::from(true));
        assert!(traj.validate().is_empty(), "{:?}", traj.validate());
    }

    #[test]
    fn exec_records_pair_tool_calls_and_embed_subagents() {
        let mut started = record(ExecEventKind::ToolCallStarted, 1000);
        started.run_id = Some("run-1".to_string());
        started.tool = Some("read_file".to_string());
        started.call_id = Some("call-1".to_string());
        started.arg_keys = vec!["path".to_string()];
        let mut finished = record(ExecEventKind::ToolCallFinished, 1100);
        finished.call_id = Some("call-1".to_string());
        finished.tool = Some("read_file".to_string());
        finished.outcome = Some("ok".to_string());
        finished.duration_ms = Some(12);
        finished.result_bytes = Some(34);
        let mut spawn = record(ExecEventKind::SubagentSpawned, 1200);
        spawn.subagent_id = Some("sub-9".to_string());
        spawn.backend = Some("local".to_string());
        spawn.role_hint = Some("planner".to_string());
        spawn.task_summary = Some("plan it".to_string());
        let mut sub_done = record(ExecEventKind::SubagentFinished, 1300);
        sub_done.subagent_id = Some("sub-9".to_string());
        sub_done.status = Some("done".to_string());
        let records = vec![started, finished, spawn, sub_done];

        let mut reg = SubagentRecord::new("sub-9".to_string(), "local", "planner", "plan it");
        reg.status = SubagentStatus::Done;
        reg.started_at_ms = 1200;
        reg.finished_at_ms = Some(1300);

        let traj = build_snapshot_from(&meta(), &[], &records, &[reg]);
        // system + tool step + spawn step; paired finishes fold in.
        assert_eq!(traj.steps.len(), 3);
        let tool_step = &traj.steps[1];
        assert_eq!(tool_step.tool_calls[0].function_name, "read_file");
        assert_eq!(
            tool_step.tool_calls[0].arguments,
            serde_json::json!({ "arg_keys": ["path"] })
        );
        let obs = &tool_step.observation.as_ref().unwrap().results[0];
        assert_eq!(obs.source_call_id.as_deref(), Some("call-1"));
        assert!(obs.content.as_deref().unwrap().contains("outcome=ok"));
        assert_eq!(
            tool_step.timestamp.as_deref(),
            Some("1970-01-01T00:00:01.000Z")
        );
        let spawn_step = &traj.steps[2];
        let r = &spawn_step.observation.as_ref().unwrap().results[0];
        assert_eq!(
            r.subagent_trajectory_ref[0].trajectory_id.as_deref(),
            Some("subagent-sub-9")
        );
        assert_eq!(traj.subagent_trajectories.len(), 1);
        assert_eq!(
            traj.subagent_trajectories[0].trajectory_id.as_deref(),
            Some("subagent-sub-9")
        );
        assert_eq!(traj.subagent_trajectories[0].steps[0].step_id, 1);
        assert!(traj.validate().is_empty(), "{:?}", traj.validate());
    }

    #[test]
    fn pruned_subagent_spawn_still_resolves() {
        let mut spawn = record(ExecEventKind::SubagentSpawned, 1000);
        spawn.subagent_id = Some("gone".to_string());
        spawn.task_summary = Some("old task".to_string());
        let traj = build_snapshot_from(&meta(), &[], &[spawn], &[]);
        assert_eq!(traj.subagent_trajectories.len(), 1);
        assert_eq!(
            traj.subagent_trajectories[0].extra["registry_record_pruned"],
            Value::from(true)
        );
        assert!(traj.validate().is_empty(), "{:?}", traj.validate());
    }

    #[test]
    fn dangling_tool_call_is_marked_not_dropped() {
        let mut started = record(ExecEventKind::ToolCallStarted, 1000);
        started.tool = Some("run_shell".to_string());
        started.call_id = Some("call-x".to_string());
        let steps = steps_from_exec_records(&[started], &meta());
        assert_eq!(steps.len(), 1);
        let obs = &steps[0].observation.as_ref().unwrap().results[0];
        assert_eq!(obs.extra["dangling"], Value::from(true));
    }

    #[test]
    fn runtime_trace_steps_carry_real_args_and_observation() {
        use crate::agents::runtime_trace::{RuntimeStep, RuntimeTrace};
        let trace = RuntimeTrace {
            steps: vec![RuntimeStep {
                step_number: 1,
                llm_prompt: Some("do it".to_string()),
                llm_response: Some("working".to_string()),
                tool_name: Some("read_file".to_string()),
                tool_args: Some(serde_json::json!({ "path": "a.txt" })),
                tool_result: Some(Value::String("contents".to_string())),
                ..RuntimeStep::default()
            }],
        };
        let traj = AtifTrajectory::new(&meta(), steps_from_runtime_trace(&trace));
        assert_eq!(traj.steps.len(), 2);
        assert_eq!(traj.steps[1].llm_call_count, Some(1));
        assert_eq!(
            traj.steps[1].tool_calls[0].arguments,
            serde_json::json!({ "path": "a.txt" })
        );
        assert_eq!(
            traj.steps[1].observation.as_ref().unwrap().results[0]
                .content
                .as_deref(),
            Some("contents")
        );
        assert!(traj.validate().is_empty(), "{:?}", traj.validate());
    }

    #[test]
    fn serializer_is_deterministic_and_round_trips() {
        let mut step = AtifStep::agent("hi").with_llm_call_count(1);
        step.extra.insert("z_last".to_string(), Value::from(1));
        step.extra.insert("a_first".to_string(), Value::from(2));
        step.tool_calls.push(ToolCall::new(
            "c1",
            "tool",
            serde_json::json!({ "b": 1, "a": 2 }),
        ));
        let traj = AtifTrajectory::new(&meta(), vec![AtifStep::user("go"), step]);
        let one = traj.to_json_string().unwrap();
        let two = traj.to_json_string().unwrap();
        assert_eq!(one, two);
        assert!(one.ends_with('\n'));
        // Canonical key order: a before b inside arguments.
        let a_pos = one.find("\"a\": 2").unwrap();
        let b_pos = one.find("\"b\": 1").unwrap();
        assert!(a_pos < b_pos);
        let back: AtifTrajectory = serde_json::from_str(&one).unwrap();
        assert_eq!(back, traj);
        assert!(back.validate().is_empty());
    }

    #[test]
    fn validate_catches_broken_references_and_sequences() {
        let mut step = AtifStep::agent("hi");
        step.observation = Some(Observation {
            results: vec![ObservationResult::text(Some("nope".to_string()), "orphan")],
        });
        let mut traj = AtifTrajectory::new(&meta(), vec![step]);
        traj.steps[0].step_id = 7;
        let errors = traj.validate();
        assert!(errors.iter().any(|e| e.contains("step_id")), "{errors:?}");
        assert!(
            errors.iter().any(|e| e.contains("source_call_id")),
            "{errors:?}"
        );
    }

    #[test]
    fn non_object_tool_arguments_are_wrapped() {
        let call = ToolCall::new("c", "t", Value::String("raw".to_string()));
        assert_eq!(call.arguments, serde_json::json!({ "value": "raw" }));
        let call = ToolCall::new("c", "t", Value::Null);
        assert_eq!(call.arguments, serde_json::json!({}));
    }

    #[test]
    fn write_atomic_creates_parent_and_replaces() {
        let dir =
            std::env::temp_dir().join(format!("helix-trajectory-test-{}", std::process::id()));
        let path = dir.join("nested").join(DEFAULT_FILE_NAME);
        let traj = AtifTrajectory::new(&meta(), vec![AtifStep::user("go")]);
        traj.write_atomic(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let back: AtifTrajectory = serde_json::from_str(&text).unwrap();
        assert_eq!(back.steps.len(), 1);
        // Second write replaces cleanly, no temp litter.
        traj.write_atomic(&path).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn export_async_writes_off_runtime_threads() {
        let dir = std::env::temp_dir().join(format!(
            "helix-trajectory-async-test-{}",
            std::process::id()
        ));
        let path = dir.join(DEFAULT_FILE_NAME);
        let traj = AtifTrajectory::new(&meta(), vec![AtifStep::user("go")]);
        let written = export_async(path.clone(), traj).await.unwrap();
        assert_eq!(written, path);
        assert!(path.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
