//! Harness eval lab core (task 505, phase B1 of the harness-lab spec
//! John approved 2026-12-30).
//!
//! A fixed, versioned set of Rust tasks (`eval/tasks.toml` +
//! `eval/tasks/<id>/` fixtures) is run per named profile through the
//! real Helix worker loop (`OllamaLlmImpl::chat_with_tools`) with an
//! eval-only tool allowlist, scored deterministically, and reported
//! as Markdown + JSON with an ATIF trajectory per run. Rook oversees
//! and proposes; John merges. Nothing here edits skills, prompts, or
//! config, and there is no nightly routine in B1 — `helix eval` is a
//! manual operator action, off the hot path like `export-trajectory`.
//!
//! Load-bearing rules (spec §3.5/§3.6):
//! - **No silent fallback, ever.** The profile pins one backend entry
//!   from `[[backends]]`; if it is unreachable the run aborts as an
//!   infra failure. A fallback backend must never masquerade as a
//!   quality score (the Dec 30 desktop-routing lesson).
//! - **Local-only profiles in B1.** A profile whose backend URL is
//!   not loopback/private/`.local` is refused before anything runs.
//!   Cloud profiles (and their $2 budget gate) arrive in B2; the
//!   gate function exists now so the refusal shape is tested.
//! - **Infra vs task failure split.** Backend unreachable, timeout,
//!   and scorer-cannot-run are `Infra`; a scored red test or wrong
//!   answer is `Fail`. They are never averaged together.
//! - **Held-out split.** Manifest marks each task train/held-out.
//!   Held-out tasks run and report pass/fail, but no optimizer path
//!   exists in B1 and the report labels them so tuning decisions do
//!   not quietly consume them (AGL-SKILL lesson).
//! - **Eval toolset allowlist.** No mail, no mess hall, no Home
//!   Assistant, no server updates, no spawn. Enforced by filtering
//!   tool definitions AND by the dispatch guard in `execute_eval_tool`
//!   tests; dynamic MCP/OKF (`__`) tools never pass.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Tools an eval agent may use. Editing happens through `run_shell`
/// confined to the run root (see `run_eval`); reading through the
/// repo tools confined to the task copy (process CWD). `fetch_ref`
/// stays so reference-based results (task 503) are measurable.
pub const EVAL_TOOLS: &[&str] = &[
    "repo_glob",
    "repo_read",
    "repo_grep",
    "scan_directory",
    "run_shell",
    "fetch_ref",
    "skill_lookup",
];

/// Default repeats per (task × profile), spec §3.5.
pub const DEFAULT_REPEATS: usize = 3;
/// Cloud budget cap for a future B2 cloud profile (spec §3.6).
pub const DEFAULT_CLOUD_BUDGET_USD: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Split {
    Train,
    HeldOut,
}

impl Split {
    pub fn as_str(self) -> &'static str {
        match self {
            Split::Train => "train",
            Split::HeldOut => "held-out",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Family {
    FixBuild,
    Implement,
    Qa,
}

impl Family {
    pub fn as_str(self) -> &'static str {
        match self {
            Family::FixBuild => "fix-build",
            Family::Implement => "implement",
            Family::Qa => "qa",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScorerKind {
    /// `cargo test` green in the task copy.
    CargoTest,
    /// Hidden tests (kept outside the fixture) copied in, then
    /// `cargo test` green.
    HiddenTests,
    /// Final answer contains every expected substring (case-insensitive).
    Contains,
}

impl ScorerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ScorerKind::CargoTest => "cargo-test",
            ScorerKind::HiddenTests => "hidden-tests",
            ScorerKind::Contains => "contains",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTask {
    pub id: String,
    pub family: Family,
    pub split: Split,
    pub prompt: String,
    pub scorer: ScorerKind,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Expected substrings for `contains` scoring.
    #[serde(default)]
    pub expect: Vec<String>,
}

fn default_timeout_secs() -> u64 {
    600
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub tasks: Vec<EvalTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    /// Name of a `[[backends]]` entry in config.toml. The entry
    /// supplies URL/model/kind/key; secrets never live in eval/.
    pub backend: String,
    #[serde(default = "default_max_tool_rounds")]
    pub max_tool_rounds: usize,
    /// Reference-based tool results on/off (A/B axis, measured in B2;
    /// recorded in the report harness block now).
    #[serde(default = "default_true")]
    pub refs_enabled: bool,
    /// Per-round generation cap (task 505.6). Unbounded, Magnitude
    /// defaults to high reasoning / 32768 tokens and one round can
    /// outlive the task timeout.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Reasoning effort sent to OpenAI-kind backends (505.6);
    /// ignored on Ollama kind. One of none/low/medium/high.
    #[serde(default = "default_reasoning_effort")]
    pub reasoning_effort: String,
}

fn default_max_tool_rounds() -> usize {
    25
}
fn default_max_tokens() -> u32 {
    // 505.7: 4096 still let final rounds run 137-144s at ~34 tok/s.
    1024
}
fn default_reasoning_effort() -> String {
    "none".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct Profiles {
    pub profiles: Vec<Profile>,
}

pub fn parse_manifest(toml_str: &str) -> Result<Manifest, String> {
    let manifest: Manifest =
        toml::from_str(toml_str).map_err(|e| format!("eval/tasks.toml parse failed: {e}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

pub fn parse_profiles(toml_str: &str) -> Result<Profiles, String> {
    let profiles: Profiles =
        toml::from_str(toml_str).map_err(|e| format!("eval/profiles.toml parse failed: {e}"))?;
    if profiles.profiles.is_empty() {
        return Err("eval/profiles.toml defines no profiles".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    for p in &profiles.profiles {
        if !seen.insert(p.name.clone()) {
            return Err(format!("duplicate eval profile name '{}'", p.name));
        }
        if p.max_tokens == 0 || p.max_tokens > 32768 {
            return Err(format!(
                "eval profile '{}' max_tokens {} out of range 1..=32768",
                p.name, p.max_tokens
            ));
        }
        if !matches!(
            p.reasoning_effort.as_str(),
            "none" | "low" | "medium" | "high"
        ) {
            return Err(format!(
                "eval profile '{}' reasoning_effort '{}' must be none/low/medium/high",
                p.name, p.reasoning_effort
            ));
        }
        if p.max_tool_rounds == 0 {
            return Err(format!(
                "eval profile '{}' has zero max_tool_rounds",
                p.name
            ));
        }
    }
    Ok(profiles)
}

/// Manifest invariants: unique ids, both splits present, contains
/// tasks carry expectations, ids are path-safe (they become dirs).
pub fn validate_manifest(manifest: &Manifest) -> Result<(), String> {
    if manifest.tasks.is_empty() {
        return Err("eval manifest has no tasks".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    let mut train = 0usize;
    let mut held = 0usize;
    for t in &manifest.tasks {
        if !seen.insert(t.id.clone()) {
            return Err(format!("duplicate eval task id '{}'", t.id));
        }
        if t.id.is_empty()
            || !t
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(format!(
                "eval task id '{}' must be lowercase ascii, digits, dashes",
                t.id
            ));
        }
        match t.split {
            Split::Train => train += 1,
            Split::HeldOut => held += 1,
        }
        if t.scorer == ScorerKind::Contains && t.expect.is_empty() {
            return Err(format!(
                "eval task '{}' uses contains scoring but has no expect list",
                t.id
            ));
        }
        if t.timeout_secs == 0 {
            return Err(format!("eval task '{}' has zero timeout", t.id));
        }
    }
    if train == 0 || held == 0 {
        return Err(format!(
            "eval manifest needs both splits (train={train} held-out={held})"
        ));
    }
    Ok(())
}

/// True when a backend URL is loopback, private LAN, or `.local`.
/// B1 profiles are local-only; anything else is refused, not routed.
pub fn is_local_url(url: &str) -> bool {
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', ':', '?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".local") || host == "::1" {
        return true;
    }
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Err(_) => false,
    }
}

/// Budget gate (spec §3.6). Local profiles cost electricity only and
/// always pass. A cloud estimate over the cap refuses before any
/// call; B1 has no cloud profiles, so this guards B2's shape.
pub fn budget_gate(estimated_usd: f64, cap_usd: f64, local: bool) -> Result<(), String> {
    if local {
        return Ok(());
    }
    if estimated_usd > cap_usd {
        return Err(format!(
            "eval budget gate: estimated ${estimated_usd:.2} exceeds cap ${cap_usd:.2}; refusing to start"
        ));
    }
    Ok(())
}

/// Eval tool definitions: allowlist only, dynamic `__` tools excluded
/// (unlike the commander trim, which passes them through).
pub fn eval_tool_definitions() -> Value {
    // Static definitions only (task 505.6): tool_definitions()
    // merges MCP/OKF dynamic tools and spawns MCP servers on first
    // fetch — eval must never do either.
    let arr = crate::tools::static_tool_definitions().clone();
    Value::Array(
        arr.into_iter()
            .filter(|d| {
                let name = d
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|n| n.as_str())
                    .unwrap_or("");
                EVAL_TOOLS.contains(&name)
            })
            .collect(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Pass,
    Fail,
    /// Backend/scorer infrastructure failed; not a quality signal.
    Infra,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
            Verdict::Infra => "infra",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub task_id: String,
    pub family: Family,
    pub split: Split,
    pub profile: String,
    pub repeat: usize,
    pub verdict: Verdict,
    pub detail: String,
    pub wall_ms: u64,
    pub trajectory: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalReport {
    pub profile: String,
    pub backend: String,
    pub model: String,
    pub started_ms: u64,
    pub repeats: usize,
    pub runs: Vec<RunRecord>,
}

impl EvalReport {
    /// Pass rate over scored (non-infra) runs of one split; None when
    /// nothing scored. Infra never dilutes or inflates quality.
    pub fn pass_rate(&self, split: Option<Split>) -> Option<f64> {
        let scored: Vec<&RunRecord> = self
            .runs
            .iter()
            .filter(|r| r.verdict != Verdict::Infra)
            .filter(|r| split.is_none_or(|s| r.split == s))
            .collect();
        if scored.is_empty() {
            return None;
        }
        let pass = scored.iter().filter(|r| r.verdict == Verdict::Pass).count();
        Some(pass as f64 / scored.len() as f64)
    }

    /// Tasks with mixed scored verdicts across repeats (flaky, §3.5).
    pub fn flaky_tasks(&self) -> Vec<String> {
        let mut by_task: BTreeMap<&str, Vec<Verdict>> = BTreeMap::new();
        for r in &self.runs {
            if r.verdict != Verdict::Infra {
                by_task.entry(&r.task_id).or_default().push(r.verdict);
            }
        }
        by_task
            .into_iter()
            .filter(|(_, v)| v.contains(&Verdict::Pass) && v.contains(&Verdict::Fail))
            .map(|(id, _)| id.to_string())
            .collect()
    }

    pub fn median_wall_ms(&self) -> Option<u64> {
        let mut walls: Vec<u64> = self
            .runs
            .iter()
            .filter(|r| r.verdict != Verdict::Infra)
            .map(|r| r.wall_ms)
            .collect();
        if walls.is_empty() {
            return None;
        }
        walls.sort_unstable();
        Some(walls[walls.len() / 2])
    }

    pub fn to_markdown(&self) -> String {
        let fmt_rate = |r: Option<f64>| match r {
            Some(v) => format!("{:.0}%", v * 100.0),
            None => "n/a (no scored runs)".to_string(),
        };
        let infra = self
            .runs
            .iter()
            .filter(|r| r.verdict == Verdict::Infra)
            .count();
        let mut out = String::new();
        out.push_str(&format!(
            "# Helix eval lab report — profile {}\n\n",
            self.profile
        ));
        out.push_str(&format!(
            "Backend `{}` model `{}` · repeats {} · runs {} · infra failures {}\n\n",
            self.backend,
            self.model,
            self.repeats,
            self.runs.len(),
            infra
        ));
        out.push_str(&format!(
            "- Pass rate (all scored): {}\n- Train: {}\n- Held-out: {}\n- Median wall: {} ms\n",
            fmt_rate(self.pass_rate(None)),
            fmt_rate(self.pass_rate(Some(Split::Train))),
            fmt_rate(self.pass_rate(Some(Split::HeldOut))),
            self.median_wall_ms()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "n/a".to_string())
        ));
        let flaky = self.flaky_tasks();
        if !flaky.is_empty() {
            out.push_str(&format!("- Flaky tasks: {}\n", flaky.join(", ")));
        }
        out.push_str("\n| Task | Family | Split | Repeat | Verdict | Wall ms | Detail |\n");
        out.push_str("|---|---|---|---|---|---|---|\n");
        for r in &self.runs {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} |\n",
                r.task_id,
                r.family.as_str(),
                r.split.as_str(),
                r.repeat,
                r.verdict.as_str(),
                r.wall_ms,
                r.detail
                    .replace('|', "/")
                    .chars()
                    .take(120)
                    .collect::<String>()
            ));
        }
        out.push_str(
            "\nHeld-out tasks report pass/fail only; do not tune against them. \
             Infra verdicts are excluded from pass rates.\n",
        );
        out
    }
}

/// Score a finished task copy. `final_answer` is the agent's last
/// message (contains scoring); cargo scorers ignore it. Scorer
/// process failure to even start is Infra; a red test is Fail.
pub fn score_task(
    task: &EvalTask,
    task_dir: &Path,
    hidden_dir: &Path,
    final_answer: &str,
) -> (Verdict, String) {
    match task.scorer {
        ScorerKind::Contains => {
            let hay = final_answer.to_ascii_lowercase();
            let missing: Vec<&str> = task
                .expect
                .iter()
                .filter(|e| !hay.contains(&e.to_ascii_lowercase()))
                .map(|e| e.as_str())
                .collect();
            if missing.is_empty() {
                (Verdict::Pass, "all expected substrings present".to_string())
            } else {
                (Verdict::Fail, format!("missing: {}", missing.join(", ")))
            }
        }
        ScorerKind::CargoTest | ScorerKind::HiddenTests => {
            if task.scorer == ScorerKind::HiddenTests {
                let src = hidden_dir.join(format!("{}.rs", task.id));
                let dst_dir = task_dir.join("tests");
                if let Err(e) = std::fs::create_dir_all(&dst_dir)
                    .and_then(|_| std::fs::copy(&src, dst_dir.join("hidden.rs")).map(|_| ()))
                {
                    return (
                        Verdict::Infra,
                        format!("hidden tests unavailable ({}): {e}", src.display()),
                    );
                }
            }
            run_cargo_test(task_dir)
        }
    }
}

fn run_cargo_test(task_dir: &Path) -> (Verdict, String) {
    // Target dir inside the run copy: never /tmp, never shared with
    // the live repo build (quota + contamination).
    let output = std::process::Command::new("cargo")
        .args(["test", "--quiet"])
        .current_dir(task_dir)
        .env("CARGO_TARGET_DIR", task_dir.join("target"))
        .env("CARGO_NET_OFFLINE", "true")
        .output();
    match output {
        Err(e) => (Verdict::Infra, format!("cargo test could not start: {e}")),
        Ok(out) if out.status.success() => (Verdict::Pass, "cargo test green".to_string()),
        Ok(out) => {
            let tail: String = String::from_utf8_lossy(&out.stderr)
                .lines()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" ");
            (Verdict::Fail, format!("cargo test red: {tail}"))
        }
    }
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "target" {
            continue;
        }
        let to = dst.join(&name);
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Inputs for one run's ATIF trajectory.
pub struct TrajectoryArgs<'a> {
    pub task: &'a EvalTask,
    pub profile: &'a Profile,
    pub model: &'a str,
    pub repeat: usize,
    pub verdict: Verdict,
    pub detail: &'a str,
    pub wall_ms: u64,
    pub final_answer: &'a str,
}

/// ATIF trajectory for one eval run, eval fields in `extra`
/// (spec §3.4, no schema break).
pub fn eval_trajectory(args: &TrajectoryArgs<'_>) -> crate::trajectory::AtifTrajectory {
    let TrajectoryArgs {
        task,
        profile,
        model,
        repeat,
        verdict,
        detail,
        wall_ms,
        final_answer,
    } = *args;
    let mut extra = crate::trajectory::Extra::new();
    extra.insert("eval.task_id".to_string(), json!(task.id));
    extra.insert("eval.profile".to_string(), json!(profile.name));
    extra.insert("eval.split".to_string(), json!(task.split.as_str()));
    extra.insert("eval.repeat".to_string(), json!(repeat));
    extra.insert(
        "eval.scorer".to_string(),
        json!({
            "kind": task.scorer.as_str(),
            "verdict": verdict.as_str(),
            "detail": detail,
        }),
    );
    extra.insert("eval.wall_ms".to_string(), json!(wall_ms));
    extra.insert(
        "harness".to_string(),
        json!({
            "helix_version": env!("CARGO_PKG_VERSION"),
            "tool_trim": "eval-allowlist",
            "refs_enabled": profile.refs_enabled,
            "max_tool_rounds": profile.max_tool_rounds,
            "max_tokens": profile.max_tokens,
            "reasoning_effort": profile.reasoning_effort,
        }),
    );
    let meta = crate::trajectory::ExportMeta {
        model_name: Some(model.to_string()),
        extra,
        ..crate::trajectory::ExportMeta::default()
    };
    crate::trajectory::AtifTrajectory::new(
        &meta,
        vec![
            crate::trajectory::AtifStep::user(task.prompt.clone()),
            crate::trajectory::AtifStep::agent(final_answer.to_string()),
        ],
    )
}

/// Resolve `path` against the current directory NOW (task 505.4
/// drill fix). The runner chdirs into each task copy, so any
/// relative eval/out/config path kept past startup silently
/// re-points at the task copy: fixture copies failed for 29 of 30
/// runs on the R630 drill, and the relative shell-confinement base
/// made every `run_shell` call unusable on run 1 (the model looped
/// to the 600s task timeout with no working edit/test path).
/// Canonicalizes when the path exists; otherwise joins onto the
/// current dir (out dirs do not exist yet).
pub fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Fail fast before any backend call when a fixture (or hidden
/// test file) is missing — a missing fixture must never burn a
/// task timeout or masquerade as 30 infra verdicts.
fn preflight_fixtures(eval_dir: &Path, manifest: &Manifest) -> Result<(), String> {
    let mut missing: Vec<String> = Vec::new();
    for task in &manifest.tasks {
        let fixture = eval_dir.join("tasks").join(&task.id);
        if !fixture.is_dir() {
            missing.push(fixture.display().to_string());
        }
        if task.scorer == ScorerKind::HiddenTests {
            let hidden = eval_dir.join("hidden").join(format!("{}.rs", task.id));
            if !hidden.is_file() {
                missing.push(hidden.display().to_string());
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "eval preflight: {} fixture path(s) missing under {}: {}; aborting before any backend call",
            missing.len(),
            eval_dir.display(),
            missing.join(", ")
        ))
    }
}

#[derive(Clone)]
pub struct EvalRunConfig {
    pub eval_dir: PathBuf,
    pub out_dir: PathBuf,
    pub profile_name: String,
    pub repeats: usize,
    pub config_str: String,
}

/// Run one profile over the manifest. Aborts (Err) before any task
/// when the profile/backend is missing, non-local, over budget, or
/// unreachable — no silent fallback to another backend.
pub async fn run_eval(cfg_in: &EvalRunConfig) -> Result<EvalReport, String> {
    // Eval never spawns MCP servers (task 505.6).
    crate::mcp_client::disable_for_process();
    // Absolutize before anything can chdir (see `absolutize`).
    let owned = EvalRunConfig {
        eval_dir: absolutize(&cfg_in.eval_dir),
        out_dir: absolutize(&cfg_in.out_dir),
        ..cfg_in.clone()
    };
    let cfg = &owned;
    let manifest = parse_manifest(
        &std::fs::read_to_string(cfg.eval_dir.join("tasks.toml"))
            .map_err(|e| format!("cannot read eval/tasks.toml: {e}"))?,
    )?;
    let profiles = parse_profiles(
        &std::fs::read_to_string(cfg.eval_dir.join("profiles.toml"))
            .map_err(|e| format!("cannot read eval/profiles.toml: {e}"))?,
    )?;
    let profile = profiles
        .profiles
        .iter()
        .find(|p| p.name == cfg.profile_name)
        .ok_or_else(|| format!("no eval profile named '{}'", cfg.profile_name))?
        .clone();
    // Preflight before the backend is even probed.
    preflight_fixtures(&cfg.eval_dir, &manifest)?;
    let (backends, _warnings) = crate::io::ollama::parse_backend_configs(&cfg.config_str);
    let backend = backends
        .iter()
        .find(|b| b.name == profile.backend)
        .ok_or_else(|| {
            format!(
                "eval profile '{}' pins backend '{}', which is not in [[backends]]; refusing to fall back",
                profile.name, profile.backend
            )
        })?
        .clone();
    if !is_local_url(&backend.url) {
        return Err(format!(
            "eval profile '{}' backend '{}' is not local ({}); B1 profiles are local-only",
            profile.name, backend.name, backend.url
        ));
    }
    budget_gate(0.0, DEFAULT_CLOUD_BUDGET_USD, true)?;
    if !crate::io::ollama::backend_reachable(&backend.url, backend.kind, backend.api_key.as_deref())
        .await
    {
        return Err(format!(
            "eval backend '{}' at {} is unreachable; aborting with no fallback (infra, not a score)",
            backend.name, backend.url
        ));
    }

    std::fs::create_dir_all(&cfg.out_dir)
        .map_err(|e| format!("cannot create eval out dir: {e}"))?;
    // Shell confinement for the whole run: run_shell enabled only
    // inside this process, base = out_dir; each task copy is a
    // subdir the prompt names as workdir.
    let shell_cfg = cfg.out_dir.join("eval-shell-config.toml");
    std::fs::write(
        &shell_cfg,
        format!(
            "[shell]\nenabled = true\nworkdir = {:?}\nallow_absolute_paths = false\n",
            cfg.out_dir.display().to_string()
        ),
    )
    .map_err(|e| format!("cannot write eval shell config: {e}"))?;
    crate::tools::shell_tool::set_config_path(shell_cfg);

    let started_ms = crate::utils::now_ms();
    let mut report = EvalReport {
        profile: profile.name.clone(),
        backend: backend.name.clone(),
        model: backend.model.clone(),
        started_ms,
        repeats: cfg.repeats,
        runs: Vec::new(),
    };
    let original_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    for task in &manifest.tasks {
        for repeat in 1..=cfg.repeats {
            println!(
                "eval {}/{} repeat {}/{} ...",
                profile.name, task.id, repeat, cfg.repeats
            );
            let _ = std::io::stdout().flush();
            let record = run_one(cfg, task, &profile, &backend, repeat).await;
            // run_one chdirs into the task copy; restore between
            // runs so nothing relative can drift (paths are already
            // absolute — this is belt and braces).
            let _ = std::env::set_current_dir(&original_cwd);
            println!(
                "eval {}/{} repeat {}/{}: {} ({} ms) {}",
                profile.name,
                task.id,
                repeat,
                cfg.repeats,
                record.verdict.as_str(),
                record.wall_ms,
                record.detail
            );
            let _ = std::io::stdout().flush();
            report.runs.push(record);
        }
    }
    let _ = std::env::set_current_dir(&original_cwd);

    let md_path = cfg.out_dir.join("report.md");
    let json_path = cfg.out_dir.join("report.json");
    std::fs::write(&md_path, report.to_markdown())
        .map_err(|e| format!("cannot write {}: {e}", md_path.display()))?;
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(&report).unwrap_or_default(),
    )
    .map_err(|e| format!("cannot write {}: {e}", json_path.display()))?;
    Ok(report)
}

/// Eval retry policy (task 505.6): a timed-out local generation is
/// never retried — retrying re-bills the same minutes-long round.
pub fn eval_retry_policy() -> crate::io::retry::RetryPolicy {
    crate::io::retry::RetryPolicy::no_retry()
}

async fn run_one(
    cfg: &EvalRunConfig,
    task: &EvalTask,
    profile: &Profile,
    backend: &crate::io::ollama::BackendConfig,
    repeat: usize,
) -> RunRecord {
    let started = Instant::now();
    let base = RunRecord {
        task_id: task.id.clone(),
        family: task.family,
        split: task.split,
        profile: profile.name.clone(),
        repeat,
        verdict: Verdict::Infra,
        detail: String::new(),
        wall_ms: 0,
        trajectory: None,
    };
    let task_copy = cfg.out_dir.join(format!("{}-r{}", task.id, repeat));
    let fixture = cfg.eval_dir.join("tasks").join(&task.id);
    if let Err(e) = copy_dir(&fixture, &task_copy) {
        return RunRecord {
            detail: format!("fixture copy failed ({}): {e}", fixture.display()),
            wall_ms: started.elapsed().as_millis() as u64,
            ..base
        };
    }
    // Repo tools confine to process CWD; eval runs sequentially.
    let _ = std::env::set_current_dir(&task_copy);
    let prompt = format!(
        "You are running an eval task in a throwaway copy of a small Rust crate. \
         The crate is your current directory for repo_read/repo_grep/repo_glob. \
         For run_shell, pass workdir \"{}-r{}\" and run cargo commands there. \
         Fix or implement what is asked, verify with cargo test, then give a short final answer.\n\nTask: {}",
        task.id, repeat, task.prompt
    );
    let client = crate::io::ollama::llm_impl::OllamaLlmImpl::with_kind(
        backend.url.clone(),
        backend.model.clone(),
        backend.kind,
        backend.api_key.clone(),
    )
    .with_max_tool_rounds(profile.max_tool_rounds)
    .with_generation_bounds(crate::io::ollama::llm_impl::GenerationBounds {
        max_tokens: Some(profile.max_tokens),
        reasoning_effort: Some(profile.reasoning_effort.clone()),
    })
    .with_retry_policy(eval_retry_policy())
    .with_round_progress(std::sync::Arc::new(|round, wall_ms, tools| {
        if tools.is_empty() {
            println!("  round {round}: {wall_ms} ms, final answer");
        } else {
            println!("  round {round}: {wall_ms} ms, tools {}", tools.join(","));
        }
        let _ = std::io::stdout().flush();
    }));
    use crate::io::ollama::llm_trait::OllamaLlm;
    let messages = vec![json!({"role": "user", "content": prompt})];
    let outcome = tokio::time::timeout(
        Duration::from_secs(task.timeout_secs),
        client.chat_with_tools(&messages, eval_tool_definitions()),
    )
    .await;
    let (verdict, detail, final_answer) = match outcome {
        Err(_) => (
            Verdict::Infra,
            format!("task timed out after {}s", task.timeout_secs),
            String::new(),
        ),
        Ok(Err(e)) => (
            Verdict::Infra,
            format!("backend/loop error (no fallback taken): {e}"),
            String::new(),
        ),
        Ok(Ok(answer)) => {
            let (v, d) = score_task(task, &task_copy, &cfg.eval_dir.join("hidden"), &answer);
            (v, d, answer)
        }
    };
    let wall_ms = started.elapsed().as_millis() as u64;
    let traj = eval_trajectory(&TrajectoryArgs {
        task,
        profile,
        model: &backend.model,
        repeat,
        verdict,
        detail: &detail,
        wall_ms,
        final_answer: &final_answer,
    });
    let traj_name = format!("{}-r{}-trajectory.json", task.id, repeat);
    let traj_path = cfg.out_dir.join(&traj_name);
    let trajectory = match traj.write_atomic(&traj_path) {
        Ok(()) => Some(traj_name),
        Err(_) => None,
    };
    RunRecord {
        verdict,
        detail,
        wall_ms,
        trajectory,
        ..base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, split: Split, scorer: ScorerKind) -> EvalTask {
        EvalTask {
            id: id.to_string(),
            family: Family::FixBuild,
            split,
            prompt: "fix it".to_string(),
            scorer,
            timeout_secs: 60,
            expect: vec!["needle".to_string()],
        }
    }

    #[test]
    fn manifest_requires_both_splits_and_unique_ids() {
        let one_split = Manifest {
            tasks: vec![task("a", Split::Train, ScorerKind::CargoTest)],
        };
        assert!(validate_manifest(&one_split).is_err());
        let dup = Manifest {
            tasks: vec![
                task("a", Split::Train, ScorerKind::CargoTest),
                task("a", Split::HeldOut, ScorerKind::CargoTest),
            ],
        };
        assert!(validate_manifest(&dup).is_err());
        let ok = Manifest {
            tasks: vec![
                task("a", Split::Train, ScorerKind::CargoTest),
                task("b", Split::HeldOut, ScorerKind::Contains),
            ],
        };
        assert!(validate_manifest(&ok).is_ok());
    }

    #[test]
    fn local_url_gate_accepts_lan_refuses_public() {
        assert!(is_local_url("http://192.168.1.196:10100/inference"));
        assert!(is_local_url("http://127.0.0.1:11434"));
        assert!(is_local_url("http://ollama.local:11434"));
        assert!(!is_local_url("https://generativelanguage.googleapis.com"));
        assert!(!is_local_url("https://8.8.8.8:443"));
    }

    #[test]
    fn budget_gate_refuses_cloud_over_cap() {
        assert!(budget_gate(0.0, DEFAULT_CLOUD_BUDGET_USD, true).is_ok());
        assert!(budget_gate(1.50, DEFAULT_CLOUD_BUDGET_USD, false).is_ok());
        assert!(budget_gate(2.50, DEFAULT_CLOUD_BUDGET_USD, false).is_err());
    }

    #[test]
    fn eval_allowlist_excludes_mail_hall_ha_spawn_and_dynamic() {
        let defs = eval_tool_definitions();
        let names: Vec<&str> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["function"]["name"].as_str())
            .collect();
        for banned in [
            "send_email",
            "check_inbox",
            "mess_hall_post",
            "mess_hall_read",
            "home_assistant",
            "server_update",
            "spawn_subagent",
            "browser",
        ] {
            assert!(!names.contains(&banned), "{banned} leaked into eval tools");
        }
        assert!(names.iter().all(|n| !n.contains("__")));
        assert!(names.contains(&"repo_read"));
        assert!(names.contains(&"fetch_ref"));
    }

    #[test]
    fn contains_scorer_is_case_insensitive_and_names_missing() {
        let t = task("qa", Split::Train, ScorerKind::Contains);
        let (v, _) = score_task(&t, Path::new("."), Path::new("."), "The NEEDLE is here");
        assert_eq!(v, Verdict::Pass);
        let (v, d) = score_task(&t, Path::new("."), Path::new("."), "nothing");
        assert_eq!(v, Verdict::Fail);
        assert!(d.contains("needle"));
    }

    #[test]
    fn report_math_excludes_infra_and_flags_flaky() {
        let mk = |id: &str, split: Split, verdict: Verdict| RunRecord {
            task_id: id.to_string(),
            family: Family::FixBuild,
            split,
            profile: "p".to_string(),
            repeat: 1,
            verdict,
            detail: String::new(),
            wall_ms: 100,
            trajectory: None,
        };
        let report = EvalReport {
            profile: "p".to_string(),
            backend: "desktop".to_string(),
            model: "m".to_string(),
            started_ms: 0,
            repeats: 3,
            runs: vec![
                mk("a", Split::Train, Verdict::Pass),
                mk("a", Split::Train, Verdict::Fail),
                mk("b", Split::HeldOut, Verdict::Infra),
                mk("b", Split::HeldOut, Verdict::Pass),
            ],
        };
        assert_eq!(report.pass_rate(None), Some(2.0 / 3.0));
        assert_eq!(report.pass_rate(Some(Split::HeldOut)), Some(1.0));
        assert_eq!(report.flaky_tasks(), vec!["a".to_string()]);
        assert!(report.to_markdown().contains("Held-out"));
    }

    #[test]
    fn eval_trajectory_carries_extra_fields_and_validates() {
        let t = task("a", Split::HeldOut, ScorerKind::CargoTest);
        let p = Profile {
            name: "desktop".to_string(),
            backend: "desktop magnitude".to_string(),
            max_tool_rounds: 25,
            refs_enabled: true,
            max_tokens: 4096,
            reasoning_effort: "none".to_string(),
        };
        let traj = eval_trajectory(&TrajectoryArgs {
            task: &t,
            profile: &p,
            model: "m",
            repeat: 2,
            verdict: Verdict::Pass,
            detail: "green",
            wall_ms: 42,
            final_answer: "done",
        });
        assert_eq!(traj.extra["eval.task_id"], json!("a"));
        assert_eq!(traj.extra["eval.split"], json!("held-out"));
        assert_eq!(traj.extra["eval.scorer"]["verdict"], json!("pass"));
        assert!(traj.validate().is_empty(), "{:?}", traj.validate());
    }

    #[test]
    fn absolutized_fixture_copies_after_chdir() {
        // 505.4 regression: relative eval-dir resolved at startup,
        // then the runner chdirs into a task copy — the next
        // fixture copy must still find its source.
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let eval_dir = absolutize(&root.join("eval"));
        assert!(eval_dir.is_absolute());
        let elsewhere =
            std::env::temp_dir().join(format!("helix-eval-pathfix-test-{}", std::process::id()));
        std::fs::create_dir_all(&elsewhere).unwrap();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(&elsewhere).unwrap();
        let dest = elsewhere.join("copy");
        let copied = copy_dir(&eval_dir.join("tasks").join("fix-off-by-one"), &dest);
        std::env::set_current_dir(&original).unwrap();
        assert!(copied.is_ok(), "{copied:?}");
        assert!(dest.join("Cargo.toml").exists());
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[tokio::test]
    async fn missing_fixture_preflight_aborts_before_backend() {
        // Backend is unreachable on purpose: the error must name
        // the missing fixture, proving preflight ran first.
        let dir =
            std::env::temp_dir().join(format!("helix-eval-preflight-test-{}", std::process::id()));
        let eval_dir = dir.join("eval");
        std::fs::create_dir_all(eval_dir.join("tasks")).unwrap();
        std::fs::write(
            eval_dir.join("tasks.toml"),
            "[[tasks]]\nid = \"gone\"\nfamily = \"fix-build\"\nsplit = \"train\"\nscorer = \"cargo-test\"\nprompt = \"fix\"\n\
             [[tasks]]\nid = \"also-gone\"\nfamily = \"qa\"\nsplit = \"held-out\"\nscorer = \"contains\"\nexpect = [\"x\"]\nprompt = \"q\"\n",
        )
        .unwrap();
        std::fs::write(
            eval_dir.join("profiles.toml"),
            "[[profiles]]\nname = \"desktop\"\nbackend = \"desktop magnitude\"\n",
        )
        .unwrap();
        let cfg = EvalRunConfig {
            eval_dir,
            out_dir: dir.join("out"),
            profile_name: "desktop".to_string(),
            repeats: 1,
            config_str: "[[backends]]\nname = \"desktop magnitude\"\nurl = \"http://127.0.0.1:9\"\nmodel = \"m\"\nkind = \"openai\"\n".to_string(),
        };
        let err = run_eval(&cfg).await.unwrap_err();
        assert!(err.contains("preflight"), "{err}");
        assert!(err.contains("gone"), "{err}");
        assert!(!err.contains("unreachable"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_bounds_default_and_validate() {
        let p = parse_profiles("[[profiles]]\nname = \"d\"\nbackend = \"b\"\n").unwrap();
        assert_eq!(p.profiles[0].max_tokens, 1024);
        assert_eq!(p.profiles[0].reasoning_effort, "none");
        assert!(
            parse_profiles("[[profiles]]\nname = \"d\"\nbackend = \"b\"\nmax_tokens = 0\n")
                .is_err()
        );
        assert!(
            parse_profiles("[[profiles]]\nname = \"d\"\nbackend = \"b\"\nmax_tokens = 99999\n")
                .is_err()
        );
        assert!(
            parse_profiles(
                "[[profiles]]\nname = \"d\"\nbackend = \"b\"\nreasoning_effort = \"extreme\"\n"
            )
            .is_err()
        );
        let ok = parse_profiles(
            "[[profiles]]\nname = \"d\"\nbackend = \"b\"\nmax_tokens = 1024\nreasoning_effort = \"low\"\n",
        )
        .unwrap();
        assert_eq!(ok.profiles[0].max_tokens, 1024);
    }

    #[test]
    fn eval_retry_policy_is_single_attempt() {
        assert_eq!(eval_retry_policy().max_attempts, 1);
    }

    #[test]
    fn shipped_manifest_and_profiles_parse() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("eval");
        let manifest = parse_manifest(
            &std::fs::read_to_string(root.join("tasks.toml")).expect("eval/tasks.toml ships"),
        )
        .expect("shipped manifest valid");
        assert_eq!(manifest.tasks.len(), 10);
        for t in &manifest.tasks {
            assert!(
                root.join("tasks").join(&t.id).join("Cargo.toml").exists(),
                "fixture missing for {}",
                t.id
            );
            if t.scorer == ScorerKind::HiddenTests {
                assert!(
                    root.join("hidden").join(format!("{}.rs", t.id)).exists(),
                    "hidden tests missing for {}",
                    t.id
                );
            }
        }
        let profiles = parse_profiles(
            &std::fs::read_to_string(root.join("profiles.toml")).expect("eval/profiles.toml ships"),
        )
        .expect("shipped profiles valid");
        assert!(profiles.profiles.iter().all(|p| !p.backend.is_empty()));
        assert!(
            profiles
                .profiles
                .iter()
                .all(|p| p.max_tokens == 1024 && p.reasoning_effort == "none"),
            "shipped profiles carry 505.7 generation bounds"
        );
    }
}
