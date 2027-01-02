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
    /// Playbook path (task 506, ACE phase C1) or "none" for the
    /// A/B control profile. Absent = no playbook injection.
    #[serde(default)]
    pub playbook: Option<String>,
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

// ---- Playbook (task 506, ACE phase C1) ----
// Eval-only evolving playbook: structured bullets, stable IDs,
// helpful/harmful counters in HTML comments. Landing a new version
// is a PR John merges; nothing here writes eval/playbook.md.

pub const PLAYBOOK_MAX_BULLETS: usize = 60;
pub const PLAYBOOK_MAX_CHARS: usize = 6000;
pub const PLAYBOOK_MAX_BULLET_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybookBullet {
    pub id: String,
    pub section: String,
    pub text: String,
    pub helpful: u32,
    pub harmful: u32,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Playbook {
    pub version: u32,
    pub bullets: Vec<PlaybookBullet>,
    /// Highest bullet number ever assigned (task 507). Persisted in
    /// the file header so pruning the highest bullet and merging
    /// the proposal can never make its ID reusable.
    pub id_high_water: u32,
}

impl Playbook {
    /// Text injected as the eval system message; empty when no
    /// bullets (v0 seed injects nothing).
    pub fn injection_text(&self) -> String {
        if self.bullets.is_empty() {
            return String::new();
        }
        let mut out =
            String::from("Playbook of strategies and pitfalls learned from prior eval runs:\n");
        for b in &self.bullets {
            out.push_str(&format!("- [{}] {}\n", b.id, b.text));
        }
        out
    }
}

/// Numeric part of a `pb-NNN` bullet ID; None when malformed.
pub fn bullet_number(id: &str) -> Option<u32> {
    id.strip_prefix("pb-")?
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
}

/// Render a playbook back to the canonical Markdown shape. Existing
/// bullet text/section/order are preserved (grouped by section in
/// canonical order); only counters, sources, version, and the ID
/// high-water header reflect a Curator delta — never a rewrite of
/// bullet wording (task 507).
pub fn render_playbook(pb: &Playbook) -> String {
    let high_water = pb
        .bullets
        .iter()
        .filter_map(|b| bullet_number(&b.id))
        .max()
        .unwrap_or(0)
        .max(pb.id_high_water);
    let mut out = format!("# Helix Playbook v{}\n", pb.version);
    out.push_str("<!-- generated deltas only; edit via curator proposals, John merges -->\n");
    out.push_str(&format!("<!-- id_high_water={high_water} -->\n"));
    for section in ["Strategies", "Pitfalls", "Tool notes"] {
        out.push_str(&format!("\n## {section}\n"));
        for b in pb.bullets.iter().filter(|b| b.section == section) {
            out.push_str(&format!(
                "- [{}] {} <!-- h={} x={}",
                b.id, b.text, b.helpful, b.harmful
            ));
            if !b.sources.is_empty() {
                out.push_str(&format!(" src={}", b.sources.join(",")));
            }
            out.push_str(" -->\n");
        }
    }
    out
}

/// Parse + validate playbook Markdown. Bullet shape:
/// `- [pb-001] text <!-- h=4 x=0 src=task-a,task-b -->`
pub fn parse_playbook(text: &str) -> Result<Playbook, String> {
    parse_playbook_inner(text, true)
}

/// Lenient parse for the Curator base (task 507): structural rules
/// still hold, but total/char caps do not reject — an over-cap
/// current playbook is exactly what prune proposals exist to fix.
/// Injection and candidate validation keep the strict parse.
pub fn parse_playbook_lenient(text: &str) -> Result<Playbook, String> {
    parse_playbook_inner(text, false)
}

fn parse_playbook_inner(text: &str, enforce_caps: bool) -> Result<Playbook, String> {
    let mut pb = Playbook::default();
    let mut section = String::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("# Helix Playbook v") {
            pb.version = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("<!-- id_high_water=") {
            pb.id_high_water = rest.trim_end_matches("-->").trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("## ") {
            section = rest.trim().to_string();
            if !matches!(section.as_str(), "Strategies" | "Pitfalls" | "Tool notes") {
                return Err(format!("playbook unknown section '{section}'"));
            }
        } else if line.starts_with("- [pb-") {
            let close = line
                .find(']')
                .ok_or_else(|| format!("playbook bullet missing ]: {line}"))?;
            let id = line[3..close].to_string();
            let Some(number) = bullet_number(&id) else {
                return Err(format!("playbook bullet id '{id}' is not pb-NNN"));
            };
            pb.id_high_water = pb.id_high_water.max(number);
            if !seen.insert(id.clone()) {
                return Err(format!("playbook duplicate bullet id {id}"));
            }
            let rest = line[close + 1..].trim();
            let (body, meta) = match rest.split_once("<!--") {
                Some((b, m)) => (b.trim(), m.trim_end_matches("-->").trim()),
                None => (rest, ""),
            };
            if body.is_empty() || body.chars().count() > PLAYBOOK_MAX_BULLET_CHARS {
                return Err(format!(
                    "playbook bullet {id} empty or over {PLAYBOOK_MAX_BULLET_CHARS} chars"
                ));
            }
            if section.is_empty() {
                return Err(format!("playbook bullet {id} outside a section"));
            }
            let mut bullet = PlaybookBullet {
                id,
                section: section.clone(),
                text: body.to_string(),
                helpful: 0,
                harmful: 0,
                sources: Vec::new(),
            };
            for part in meta.split_whitespace() {
                if let Some(v) = part.strip_prefix("h=") {
                    bullet.helpful = v.parse().unwrap_or(0);
                } else if let Some(v) = part.strip_prefix("x=") {
                    bullet.harmful = v.parse().unwrap_or(0);
                } else if let Some(v) = part.strip_prefix("src=") {
                    bullet.sources = v.split(',').map(str::to_string).collect();
                }
            }
            pb.bullets.push(bullet);
        }
    }
    if enforce_caps && pb.bullets.len() > PLAYBOOK_MAX_BULLETS {
        return Err(format!(
            "playbook {} bullets over cap {PLAYBOOK_MAX_BULLETS}",
            pb.bullets.len()
        ));
    }
    if enforce_caps && pb.injection_text().chars().count() > PLAYBOOK_MAX_CHARS {
        return Err(format!(
            "playbook injection over {PLAYBOOK_MAX_CHARS} chars"
        ));
    }
    Ok(pb)
}

/// Existing file for a profile playbook value, resolved against
/// the working directory then the eval dir (task 507: the Curator
/// needs the path, not just the parsed playbook).
pub fn resolve_playbook_path(eval_dir: &Path, value: &str) -> Option<PathBuf> {
    let candidates = [
        PathBuf::from(value),
        eval_dir.join(value),
        eval_dir.join(
            Path::new(value)
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new(value)),
        ),
    ];
    candidates.into_iter().find(|cand| cand.is_file())
}

/// Resolve a profile playbook value against the eval dir.
/// "none"/absent = no playbook (A/B control).
pub fn load_profile_playbook(
    eval_dir: &Path,
    profile: &Profile,
) -> Result<Option<Playbook>, String> {
    let Some(value) = profile.playbook.as_deref() else {
        return Ok(None);
    };
    if value == "none" {
        return Ok(None);
    }
    if let Some(path) = resolve_playbook_path(eval_dir, value) {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read playbook {}: {e}", path.display()))?;
        return parse_playbook(&text).map(Some);
    }
    Err(format!(
        "eval profile '{}' playbook '{}' not found under {}",
        profile.name,
        value,
        eval_dir.display()
    ))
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
    /// Playbook version injected for this run (task 507 gate
    /// evidence: candidate vs current arms must be distinguishable
    /// in report.json, not only in trajectory extra). Absent in
    /// pre-507 reports and no-playbook runs.
    #[serde(default)]
    pub playbook_version: Option<u32>,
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

    /// (pass, scored, infra) counts for one split (task 507 gate
    /// math needs the denominators, not just the rate).
    pub fn counts(&self, split: Split) -> (usize, usize, usize) {
        let mut pass = 0;
        let mut scored = 0;
        let mut infra = 0;
        for r in self.runs.iter().filter(|r| r.split == split) {
            match r.verdict {
                Verdict::Pass => {
                    pass += 1;
                    scored += 1;
                }
                Verdict::Fail => scored += 1,
                Verdict::Infra => infra += 1,
            }
        }
        (pass, scored, infra)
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
        if let Some(v) = self.playbook_version {
            out.push_str(&format!("Playbook v{v} injected.\n\n"));
        }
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
    /// Real recorded rounds (task 506); empty = synthetic fallback.
    pub rounds: &'a [crate::io::ollama::llm_impl::RecordedRound],
    pub playbook_version: Option<u32>,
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
        rounds,
        playbook_version,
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
    if let Some(v) = playbook_version {
        extra.insert("eval.playbook_version".to_string(), json!(v));
    }
    let meta = crate::trajectory::ExportMeta {
        model_name: Some(model.to_string()),
        extra,
        ..crate::trajectory::ExportMeta::default()
    };
    // Task 506: real steps when recorded — one agent step per model
    // round with tool calls + paired observations, llm_call_count 1.
    let mut steps = vec![crate::trajectory::AtifStep::user(task.prompt.clone())];
    if rounds.is_empty() {
        steps.push(crate::trajectory::AtifStep::agent(final_answer.to_string()));
    } else {
        for round in rounds {
            let mut step =
                crate::trajectory::AtifStep::agent(round.content.clone()).with_llm_call_count(1);
            step.extra
                .insert("eval.round".to_string(), json!(round.round));
            step.extra
                .insert("eval.round_wall_ms".to_string(), json!(round.wall_ms));
            for call in &round.calls {
                step.tool_calls.push(crate::trajectory::ToolCall::new(
                    if call.id.is_empty() {
                        format!("round{}-{}", round.round, call.name)
                    } else {
                        call.id.clone()
                    },
                    call.name.clone(),
                    call.arguments.clone(),
                ));
            }
            if !round.results.is_empty() {
                step.observation = Some(crate::trajectory::Observation {
                    results: round
                        .results
                        .iter()
                        .map(|r| {
                            let mut obs = crate::trajectory::ObservationResult::text(
                                if r.id.is_empty() {
                                    None
                                } else {
                                    Some(r.id.clone())
                                },
                                r.content.clone(),
                            );
                            obs.extra.insert("result_bytes".to_string(), json!(r.bytes));
                            obs
                        })
                        .collect(),
                });
            }
            steps.push(step);
        }
    }
    crate::trajectory::AtifTrajectory::new(&meta, steps)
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
fn preflight_fixtures(
    eval_dir: &Path,
    manifest: &Manifest,
    split_filter: Option<Split>,
) -> Result<(), String> {
    let mut missing: Vec<String> = Vec::new();
    for task in manifest
        .tasks
        .iter()
        .filter(|t| split_filter.is_none_or(|s| t.split == s))
    {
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
    run_eval_inner(cfg_in, None, None).await
}

/// Runner with gate plumbing (task 507): `split_filter` restricts
/// to one split (held-out-only gate arm), `playbook_override`
/// injects exactly that playbook instead of the profile field so
/// candidate vs current arms differ only in the playbook — same
/// profile, same pinned backend, same bounds, no fallback.
async fn run_eval_inner(
    cfg_in: &EvalRunConfig,
    split_filter: Option<Split>,
    playbook_override: Option<Playbook>,
) -> Result<EvalReport, String> {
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
    preflight_fixtures(&cfg.eval_dir, &manifest, split_filter)?;
    let playbook = match playbook_override {
        Some(pb) => Some(pb),
        None => load_profile_playbook(&cfg.eval_dir, &profile)?,
    };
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
        playbook_version: playbook.as_ref().map(|p| p.version),
    };
    let original_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    for task in manifest
        .tasks
        .iter()
        .filter(|t| split_filter.is_none_or(|s| t.split == s))
    {
        for repeat in 1..=cfg.repeats {
            println!(
                "eval {}/{} repeat {}/{} ...",
                profile.name, task.id, repeat, cfg.repeats
            );
            let _ = std::io::stdout().flush();
            let record = run_one(cfg, task, &profile, &backend, repeat, playbook.as_ref()).await;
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
    playbook: Option<&Playbook>,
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
    let recorder: crate::io::ollama::llm_impl::RoundRecorder =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let client = client.with_round_recorder(recorder.clone());
    use crate::io::ollama::llm_trait::OllamaLlm;
    let mut messages = Vec::new();
    if let Some(pb) = playbook {
        let injection = pb.injection_text();
        if !injection.is_empty() {
            messages.push(json!({"role": "system", "content": injection}));
        }
    }
    messages.push(json!({"role": "user", "content": prompt}));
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
    let recorded = recorder.lock().map(|r| r.clone()).unwrap_or_default();
    let traj = eval_trajectory(&TrajectoryArgs {
        task,
        profile,
        model: &backend.model,
        repeat,
        verdict,
        detail: &detail,
        wall_ms,
        final_answer: &final_answer,
        rounds: &recorded,
        playbook_version: playbook.map(|p| p.version),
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

// ---- Reflector (task 506, ACE phase C1) ----
// Reads TRAIN-split trajectories from one eval run dir, asks the
// pinned local profile backend for candidate playbook bullets.
// Held-out trajectories are never read (filter + test). Output is a
// draft proposal only; Curator/gate are C2, landing is John's PR.

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReflectionBullet {
    pub task_id: String,
    pub section: String,
    pub text: String,
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reflections {
    pub run_dir: String,
    pub profile: String,
    pub bullets: Vec<ReflectionBullet>,
    pub dropped: Vec<String>,
}

/// Concrete-bullet validation: imperative, bounded, names a
/// tool/action/check, carries evidence, no secret-ish text.
pub fn validate_reflection_bullet(b: &ReflectionBullet) -> Result<(), String> {
    if !matches!(b.section.as_str(), "Strategies" | "Pitfalls" | "Tool notes") {
        return Err(format!("unknown section '{}'", b.section));
    }
    let text = b.text.trim();
    if text.is_empty() || text.chars().count() > PLAYBOOK_MAX_BULLET_CHARS {
        return Err("bullet empty or over length cap".to_string());
    }
    // Bullet text renders into Markdown with an HTML-comment
    // metadata tail; comment markers or newlines in the text
    // would corrupt the round-trip (task 507).
    if text.contains("<!--") || text.contains("-->") || text.contains('\n') {
        return Err("bullet contains comment markers or newline".to_string());
    }
    if b.evidence.trim().is_empty() {
        return Err("bullet missing evidence quote".to_string());
    }
    let lower = text.to_ascii_lowercase();
    const ACTIONS: &[&str] = &[
        "cargo",
        "run_shell",
        "repo_read",
        "repo_grep",
        "repo_glob",
        "scan_directory",
        "fetch_ref",
        "skill_lookup",
        "read",
        "check",
        "run",
        "edit",
        "patch",
        "test",
        "verify",
        "grep",
        "search",
        "inspect",
        "avoid",
        "never",
        "before",
        "after",
    ];
    if !ACTIONS.iter().any(|a| lower.contains(a)) {
        return Err("bullet not concrete: names no tool/action/check".to_string());
    }
    const SECRETISH: &[&str] = &[
        "api_key", "api key", "password", "token=", "bearer ", "secret", "sk-", "ghp_",
    ];
    if SECRETISH.iter().any(|s| lower.contains(s)) {
        return Err("bullet contains secret-ish text".to_string());
    }
    Ok(())
}

/// Parse Reflector model JSON (array, or object with bullets key).
/// Malformed entries are dropped with a reason, never fatal.
pub fn parse_reflections(
    raw: &str,
    task_id: &str,
    max_bullets: usize,
) -> (Vec<ReflectionBullet>, Vec<String>) {
    // Tolerant extraction (task 506.5): local models wrap JSON in
    // leading/trailing prose or code fences. Try each candidate
    // start; StreamDeserializer reads one complete value (balanced,
    // string-aware) and ignores whatever follows it.
    let mut parsed: Option<Value> = None;
    let mut last_err: Option<serde_json::Error> = None;
    for (start, _) in raw.match_indices(['[', '{']) {
        let mut stream = serde_json::Deserializer::from_str(&raw[start..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(v)) => {
                parsed = Some(v);
                break;
            }
            Some(Err(e)) => last_err = Some(e),
            None => {}
        }
    }
    let value: Value = match parsed {
        Some(v) => v,
        None => {
            return (
                Vec::new(),
                vec![match last_err {
                    Some(e) => format!("{task_id}: JSON parse: {e}"),
                    None => format!("{task_id}: no JSON in reply"),
                }],
            );
        }
    };
    let items = value
        .as_array()
        .cloned()
        .or_else(|| value["bullets"].as_array().cloned())
        .unwrap_or_default();
    let mut bullets = Vec::new();
    let mut dropped = Vec::new();
    for item in items {
        let bullet = ReflectionBullet {
            task_id: task_id.to_string(),
            section: item["section"].as_str().unwrap_or("Strategies").to_string(),
            text: item["text"].as_str().unwrap_or("").to_string(),
            evidence: item["evidence"].as_str().unwrap_or("").to_string(),
        };
        match validate_reflection_bullet(&bullet) {
            Ok(()) if bullets.len() < max_bullets => bullets.push(bullet),
            Ok(()) => dropped.push(format!("{task_id}: over bullet cap")),
            Err(e) => dropped.push(format!("{task_id}: {e}")),
        }
    }
    (bullets, dropped)
}

/// Train-split trajectory files in a run dir. Held-out files are
/// refused here — this filter is the enforcement point, tested.
pub fn train_trajectory_files(run_dir: &Path, manifest: &Manifest) -> Vec<(EvalTask, PathBuf)> {
    let mut out = Vec::new();
    for task in manifest.tasks.iter().filter(|t| t.split == Split::Train) {
        for repeat in 1..=10 {
            let path = run_dir.join(format!("{}-r{}-trajectory.json", task.id, repeat));
            if path.is_file() {
                out.push((task.clone(), path));
            }
        }
    }
    out
}

pub struct ReflectConfig {
    pub eval_dir: PathBuf,
    pub run_dir: PathBuf,
    pub profile_name: String,
    pub config_str: String,
}

/// Run the Reflector. Pinned local backend unreachable aborts
/// before anything is written; no silent fallback.
pub async fn run_reflect(cfg: &ReflectConfig) -> Result<Reflections, String> {
    crate::mcp_client::disable_for_process();
    let eval_dir = absolutize(&cfg.eval_dir);
    let run_dir = absolutize(&cfg.run_dir);
    let manifest = parse_manifest(
        &std::fs::read_to_string(eval_dir.join("tasks.toml"))
            .map_err(|e| format!("cannot read eval/tasks.toml: {e}"))?,
    )?;
    let profiles = parse_profiles(
        &std::fs::read_to_string(eval_dir.join("profiles.toml"))
            .map_err(|e| format!("cannot read eval/profiles.toml: {e}"))?,
    )?;
    let profile = profiles
        .profiles
        .iter()
        .find(|p| p.name == cfg.profile_name)
        .ok_or_else(|| format!("no eval profile named '{}'", cfg.profile_name))?
        .clone();
    let (backends, _) = crate::io::ollama::parse_backend_configs(&cfg.config_str);
    let backend = backends
        .iter()
        .find(|b| b.name == profile.backend)
        .ok_or_else(|| {
            format!(
                "reflect profile '{}' pins backend '{}' not in [[backends]]; refusing to fall back",
                profile.name, profile.backend
            )
        })?
        .clone();
    if !is_local_url(&backend.url) {
        return Err(format!(
            "reflect backend '{}' is not local ({}); local-only",
            backend.name, backend.url
        ));
    }
    if !crate::io::ollama::backend_reachable(&backend.url, backend.kind, backend.api_key.as_deref())
        .await
    {
        return Err(format!(
            "reflect backend '{}' at {} unreachable; aborting, nothing written",
            backend.name, backend.url
        ));
    }
    let files = train_trajectory_files(&run_dir, &manifest);
    if files.is_empty() {
        return Err(format!(
            "no train-split trajectories in {}; run eval first (held-out is never read)",
            run_dir.display()
        ));
    }
    let client = crate::io::ollama::llm_impl::OllamaLlmImpl::with_kind(
        backend.url.clone(),
        backend.model.clone(),
        backend.kind,
        backend.api_key.clone(),
    )
    .with_generation_bounds(crate::io::ollama::llm_impl::GenerationBounds {
        max_tokens: Some(1024),
        reasoning_effort: Some("none".to_string()),
    })
    .with_retry_policy(eval_retry_policy());
    use crate::io::ollama::llm_trait::OllamaLlm;
    let mut all = Reflections {
        run_dir: run_dir.display().to_string(),
        profile: profile.name.clone(),
        bullets: Vec::new(),
        dropped: Vec::new(),
    };
    for (task, path) in &files {
        let traj_text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let traj: Value = serde_json::from_str(&traj_text)
            .map_err(|e| format!("trajectory {} parse: {e}", path.display()))?;
        let verdict = traj["extra"]["eval.scorer"]["verdict"]
            .as_str()
            .unwrap_or("unknown");
        let max_bullets = if verdict == "pass" { 1 } else { 2 };
        let steps = serde_json::to_string(&traj["steps"]).unwrap_or_default();
        let prompt = format!(
            "You are the Reflector for an eval playbook. Task {} verdict {}. \
             From the trajectory steps below, propose at most {} concrete playbook bullets \
             (strategies or pitfalls naming a tool/action/check, each <=240 chars) with a short \
             quoted evidence line from the trajectory. Reply with a JSON array only: \
             [{{\"section\":\"Strategies|Pitfalls|Tool notes\",\"text\":\"...\",\"evidence\":\"...\"}}]. \
             No secrets, no personal data.\n\nSteps: {}",
            task.id,
            verdict,
            max_bullets,
            crate::utils::truncate_str(&steps, 12000)
        );
        let reply = client
            .chat(&[json!({"role": "user", "content": prompt})])
            .await
            .map_err(|e| format!("reflect backend call failed, nothing written: {e}"))?;
        let (bullets, dropped) = parse_reflections(&reply, &task.id, max_bullets);
        all.bullets.extend(bullets);
        all.dropped.extend(dropped);
    }
    let json_path = run_dir.join("reflections.json");
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(&all).unwrap_or_default(),
    )
    .map_err(|e| format!("cannot write {}: {e}", json_path.display()))?;
    let mut md = format!(
        "# Reflections — profile {} run {}\n\nDraft only; Curator/gate are phase C2, landing is a PR John merges.\n\n",
        all.profile, all.run_dir
    );
    for b in &all.bullets {
        md.push_str(&format!(
            "- [{}] ({}) {} — evidence: {}\n",
            b.section, b.task_id, b.text, b.evidence
        ));
    }
    if !all.dropped.is_empty() {
        md.push_str("\nDropped:\n");
        for d in &all.dropped {
            md.push_str(&format!("- {d}\n"));
        }
    }
    std::fs::write(run_dir.join("reflections.md"), md)
        .map_err(|e| format!("cannot write reflections.md: {e}"))?;
    Ok(all)
}

// ---- Curator + held-out gate (task 507, ACE phase C2) ----
// Deterministic delta merge of Reflector bullets into a candidate
// playbook: add / dedupe-increment / counter update / prune
// proposals. The Curator never rewrites existing bullet wording,
// never writes eval/playbook.md, and never presents a candidate
// as mergeable without the held-out gate (or an explicit ungated /
// identical-injection marking). Landing is a PR John merges.

/// Per-section bullet cap (grow-and-refine); 3 sections x 20 = the
/// 60-bullet total cap.
pub const PLAYBOOK_SECTION_CAP: usize = 20;
/// Normalized token-set Jaccard at or above this is a near-duplicate.
pub const PLAYBOOK_DEDUPE_THRESHOLD: f64 = 0.60;
/// Harmful-counter prune threshold: x >= 3 and x > h.
pub const PLAYBOOK_PRUNE_HARMFUL_MIN: u32 = 3;
/// Gate runs use at least this many repeats per arm; repeats-1 is
/// too noisy to gate on (spec D5).
pub const GATE_MIN_REPEATS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterChange {
    pub id: String,
    /// "h" helpful or "x" harmful.
    pub counter: String,
    pub before: u32,
    pub after: u32,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneProposal {
    pub id: String,
    pub section: String,
    pub text: String,
    pub helpful: u32,
    pub harmful: u32,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddedBullet {
    pub bullet: PlaybookBullet,
    pub evidence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CuratorOutcome {
    pub candidate: Playbook,
    pub added: Vec<AddedBullet>,
    pub deduped: Vec<String>,
    pub counter_changes: Vec<CounterChange>,
    pub pruned: Vec<PruneProposal>,
    pub rejected: Vec<String>,
    pub notes: Vec<String>,
}

impl CuratorOutcome {
    /// Any delta that changes the candidate file (rejections and
    /// notes alone change nothing).
    pub fn has_changes(&self) -> bool {
        !self.added.is_empty() || !self.counter_changes.is_empty() || !self.pruned.is_empty()
    }
}

fn normalized_tokens(text: &str) -> std::collections::BTreeSet<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// Deterministic dedupe similarity: Jaccard over normalized token
/// sets (lowercase, punctuation stripped). No model judgement (D3).
pub fn bullet_similarity(a: &str, b: &str) -> f64 {
    let ta = normalized_tokens(a);
    let tb = normalized_tokens(b);
    if ta.is_empty() && tb.is_empty() {
        return 1.0;
    }
    let union = ta.union(&tb).count();
    if union == 0 {
        return 0.0;
    }
    ta.intersection(&tb).count() as f64 / union as f64
}

fn bump_counter(
    bullet: &mut PlaybookBullet,
    counter: &str,
    reason: String,
    changes: &mut Vec<CounterChange>,
) {
    let (before, after) = if counter == "h" {
        let before = bullet.helpful;
        bullet.helpful = bullet.helpful.saturating_add(1);
        (before, bullet.helpful)
    } else {
        let before = bullet.harmful;
        bullet.harmful = bullet.harmful.saturating_add(1);
        (before, bullet.harmful)
    };
    changes.push(CounterChange {
        id: bullet.id.clone(),
        counter: counter.to_string(),
        before,
        after,
        reason,
    });
}

/// Index of the weakest bullet (lowest h-x, then oldest = lowest
/// ID number), optionally restricted to one section.
fn weakest_bullet(bullets: &[PlaybookBullet], section: Option<&str>) -> Option<usize> {
    bullets
        .iter()
        .enumerate()
        .filter(|(_, b)| section.is_none_or(|s| b.section == s))
        .min_by_key(|(_, b)| {
            (
                b.helpful as i64 - b.harmful as i64,
                bullet_number(&b.id).unwrap_or(u32::MAX),
            )
        })
        .map(|(i, _)| i)
}

fn prune_at(
    bullets: &mut Vec<PlaybookBullet>,
    idx: usize,
    reason: String,
    pruned: &mut Vec<PruneProposal>,
) {
    let b = bullets.remove(idx);
    pruned.push(PruneProposal {
        id: b.id,
        section: b.section,
        text: b.text,
        helpful: b.helpful,
        harmful: b.harmful,
        reason,
    });
}

/// Train-split pass/fail counts for one task in a source report.
fn train_task_counts(report: Option<&EvalReport>, task_id: &str) -> (usize, usize) {
    let Some(report) = report else {
        return (0, 0);
    };
    let mut pass = 0;
    let mut fail = 0;
    for r in report
        .runs
        .iter()
        .filter(|r| r.split == Split::Train && r.task_id == task_id)
    {
        match r.verdict {
            Verdict::Pass => pass += 1,
            Verdict::Fail => fail += 1,
            Verdict::Infra => {}
        }
    }
    (pass, fail)
}

/// Deterministic Curator delta merge (spec §3.3).
///
/// Order: (1) outcome counters on pre-existing bullets from the
/// source run's TRAIN split only — held-out outcomes never tune
/// counters; attribution is coarse whole-playbook presence, one
/// increment per bullet per cycle, majority of scored source-family
/// train runs decides h vs x; (2) reflection bullets validated,
/// held-out/unknown sources rejected, near-duplicates merged into
/// the existing bullet (source merged, counter by source-task
/// verdict), the rest added with fresh never-reused IDs;
/// (3) prune proposals: harmful threshold, then section overflow,
/// then total/char cap overflow, weakest (h-x, oldest) first.
/// Pruning is proposed in the delta and reflected in the candidate
/// file only — nothing here touches eval/playbook.md.
pub fn curate_playbook(
    current: &Playbook,
    reflections: &[ReflectionBullet],
    manifest: Option<&Manifest>,
    source_report: Option<&EvalReport>,
) -> CuratorOutcome {
    let mut out = CuratorOutcome {
        candidate: current.clone(),
        ..CuratorOutcome::default()
    };
    let pre_existing: std::collections::HashSet<String> =
        current.bullets.iter().map(|b| b.id.clone()).collect();

    // (1) Outcome counters.
    match (manifest, source_report) {
        (Some(manifest), Some(report))
            if report.playbook_version.is_none_or(|v| v == current.version) =>
        {
            if report.playbook_version.is_none() {
                out.notes.push(
                    "source report carries no playbook version; counter attribution assumes \
                     the current playbook was injected for that run"
                        .to_string(),
                );
            }
            let family_of: BTreeMap<&str, Family> = manifest
                .tasks
                .iter()
                .map(|t| (t.id.as_str(), t.family))
                .collect();
            for bullet in out.candidate.bullets.iter_mut() {
                let families: Vec<Family> = bullet
                    .sources
                    .iter()
                    .filter_map(|s| family_of.get(s.as_str()).copied())
                    .collect();
                if families.is_empty() {
                    continue;
                }
                let mut pass = 0usize;
                let mut fail = 0usize;
                for r in report
                    .runs
                    .iter()
                    .filter(|r| r.split == Split::Train && families.contains(&r.family))
                {
                    match r.verdict {
                        Verdict::Pass => pass += 1,
                        Verdict::Fail => fail += 1,
                        Verdict::Infra => {}
                    }
                }
                if pass > fail {
                    bump_counter(
                        bullet,
                        "h",
                        format!(
                            "source-family train runs passed {pass} vs failed {fail} with playbook present (coarse attribution)"
                        ),
                        &mut out.counter_changes,
                    );
                } else if fail > pass {
                    bump_counter(
                        bullet,
                        "x",
                        format!(
                            "source-family train runs failed {fail} vs passed {pass} with playbook present (coarse attribution)"
                        ),
                        &mut out.counter_changes,
                    );
                }
            }
            out.notes.push(
                "counter attribution is coarse (whole-playbook presence, train split only); \
                 per-bullet ablation is out of scope, the held-out gate is the real verdict"
                    .to_string(),
            );
        }
        (Some(_), Some(report)) => {
            out.notes.push(format!(
                "outcome counters skipped: source report playbook v{} != current v{}",
                report.playbook_version.unwrap_or(0),
                current.version
            ));
        }
        _ => {
            out.notes.push(
                "outcome counters skipped: no source run report (or manifest) supplied".to_string(),
            );
        }
    }

    // (2) Add / dedupe reflection bullets.
    let mut next_number = current
        .bullets
        .iter()
        .filter_map(|b| bullet_number(&b.id))
        .max()
        .unwrap_or(0)
        .max(current.id_high_water);
    for reflection in reflections {
        if let Err(e) = validate_reflection_bullet(reflection) {
            out.rejected
                .push(format!("{}: {e} ({})", reflection.task_id, reflection.text));
            continue;
        }
        if reflection.task_id.is_empty()
            || !reflection
                .task_id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            out.rejected.push(format!(
                "source task id '{}' is not path-safe; bullet rejected",
                reflection.task_id
            ));
            continue;
        }
        if let Some(manifest) = manifest {
            match manifest.tasks.iter().find(|t| t.id == reflection.task_id) {
                Some(t) if t.split == Split::Train => {}
                Some(_) => {
                    out.rejected.push(format!(
                        "{}: held-out source; held-out trajectories never feed the playbook",
                        reflection.task_id
                    ));
                    continue;
                }
                None => {
                    out.rejected.push(format!(
                        "{}: unknown source task; bullet rejected",
                        reflection.task_id
                    ));
                    continue;
                }
            }
        }
        let best = out
            .candidate
            .bullets
            .iter()
            .enumerate()
            .map(|(i, b)| (i, bullet_similarity(&b.text, &reflection.text)))
            .filter(|(_, sim)| *sim >= PLAYBOOK_DEDUPE_THRESHOLD)
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        if let Some((idx, sim)) = best {
            let bullet = &mut out.candidate.bullets[idx];
            if !bullet.sources.contains(&reflection.task_id) {
                bullet.sources.push(reflection.task_id.clone());
            }
            out.deduped.push(format!(
                "{} bullet merged into {} (similarity {:.2}): {}",
                reflection.task_id, bullet.id, sim, reflection.text
            ));
            if pre_existing.contains(&bullet.id) {
                let (pass, fail) = train_task_counts(source_report, &reflection.task_id);
                if fail > pass {
                    bump_counter(
                        bullet,
                        "x",
                        format!(
                            "near-duplicate rediscovered from {} which failed {fail} vs passed {pass} with the bullet present",
                            reflection.task_id
                        ),
                        &mut out.counter_changes,
                    );
                } else {
                    bump_counter(
                        bullet,
                        "h",
                        format!(
                            "near-duplicate rediscovered from {} (independent evidence)",
                            reflection.task_id
                        ),
                        &mut out.counter_changes,
                    );
                }
            }
            continue;
        }
        let section_count = out
            .candidate
            .bullets
            .iter()
            .filter(|b| b.section == reflection.section)
            .count();
        if section_count >= PLAYBOOK_SECTION_CAP {
            out.rejected.push(format!(
                "{}: section '{}' at cap {PLAYBOOK_SECTION_CAP}; new bullet not added ({})",
                reflection.task_id, reflection.section, reflection.text
            ));
            continue;
        }
        next_number += 1;
        let bullet = PlaybookBullet {
            id: format!("pb-{next_number:03}"),
            section: reflection.section.clone(),
            text: reflection.text.trim().to_string(),
            helpful: 0,
            harmful: 0,
            sources: vec![reflection.task_id.clone()],
        };
        out.candidate.bullets.push(bullet.clone());
        out.added.push(AddedBullet {
            bullet,
            evidence: reflection.evidence.clone(),
        });
    }
    out.candidate.id_high_water = next_number.max(current.id_high_water);

    // (3) Prune proposals, never silent: every removal is listed
    // in the delta with its reason.
    let harmful_ids: Vec<String> = out
        .candidate
        .bullets
        .iter()
        .filter(|b| b.harmful >= PLAYBOOK_PRUNE_HARMFUL_MIN && b.harmful > b.helpful)
        .map(|b| b.id.clone())
        .collect();
    for id in harmful_ids {
        if let Some(idx) = out.candidate.bullets.iter().position(|b| b.id == id) {
            let b = &out.candidate.bullets[idx];
            let reason = format!(
                "harmful counter x={} >= {PLAYBOOK_PRUNE_HARMFUL_MIN} and x > h={}",
                b.harmful, b.helpful
            );
            prune_at(&mut out.candidate.bullets, idx, reason, &mut out.pruned);
        }
    }
    for section in ["Strategies", "Pitfalls", "Tool notes"] {
        while out
            .candidate
            .bullets
            .iter()
            .filter(|b| b.section == section)
            .count()
            > PLAYBOOK_SECTION_CAP
        {
            let Some(idx) = weakest_bullet(&out.candidate.bullets, Some(section)) else {
                break;
            };
            prune_at(
                &mut out.candidate.bullets,
                idx,
                format!(
                    "section '{section}' over cap {PLAYBOOK_SECTION_CAP}; weakest (h-x, oldest) first"
                ),
                &mut out.pruned,
            );
        }
    }
    while out.candidate.bullets.len() > PLAYBOOK_MAX_BULLETS
        || out.candidate.injection_text().chars().count() > PLAYBOOK_MAX_CHARS
    {
        let Some(idx) = weakest_bullet(&out.candidate.bullets, None) else {
            break;
        };
        prune_at(
            &mut out.candidate.bullets,
            idx,
            format!(
                "playbook over cap ({PLAYBOOK_MAX_BULLETS} bullets / {PLAYBOOK_MAX_CHARS} injected chars); weakest (h-x, oldest) first"
            ),
            &mut out.pruned,
        );
    }
    // A pruned just-added bullet is not an addition anymore.
    let pruned_ids: std::collections::HashSet<&str> =
        out.pruned.iter().map(|p| p.id.as_str()).collect();
    out.added
        .retain(|a| !pruned_ids.contains(a.bullet.id.as_str()));

    if out.has_changes() {
        out.candidate.version = current.version + 1;
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateStatus {
    /// Held-out pass rate did not drop; mergeable subject to
    /// John's PR approval.
    Accepted,
    /// Held-out drop, or gate inconclusive/failed. Never presented
    /// as clean; John may still override by hand.
    Rejected,
    /// Operator skipped the gate (--no-gate). Not mergeable.
    Ungated,
    /// Injected text identical to current (counter-only delta);
    /// a gate run would measure noise, not the delta.
    NotRequired,
    /// Curator produced no delta; nothing to land.
    NoChange,
}

impl GateStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GateStatus::Accepted => "ACCEPTED",
            GateStatus::Rejected => "REJECTED",
            GateStatus::Ungated => "UNGATED",
            GateStatus::NotRequired => "GATE NOT REQUIRED (identical injection)",
            GateStatus::NoChange => "NO CHANGE",
        }
    }
    /// Only an accepted gate (or identical injection) may be
    /// presented as mergeable, and even then only via John's PR.
    pub fn mergeable(self) -> bool {
        matches!(self, GateStatus::Accepted | GateStatus::NotRequired)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GateRate {
    pub pass: usize,
    pub scored: usize,
    pub infra: usize,
    pub rate: Option<f64>,
}

fn gate_rate(report: &EvalReport, split: Split) -> GateRate {
    let (pass, scored, infra) = report.counts(split);
    GateRate {
        pass,
        scored,
        infra,
        rate: report.pass_rate(Some(split)),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateVerdict {
    pub status: GateStatus,
    pub current_held_out: Option<GateRate>,
    pub candidate_held_out: Option<GateRate>,
    pub current_train: Option<GateRate>,
    pub candidate_train: Option<GateRate>,
    /// Train up + held-out down: the AGL-SKILL metric-gaming shape.
    pub gaming_suspected: bool,
    pub reasons: Vec<String>,
    pub warnings: Vec<String>,
}

impl GateVerdict {
    pub fn not_run(status: GateStatus, reason: String) -> Self {
        GateVerdict {
            status,
            current_held_out: None,
            candidate_held_out: None,
            current_train: None,
            candidate_train: None,
            gaming_suspected: false,
            reasons: vec![reason],
            warnings: Vec::new(),
        }
    }
}

/// Held-out gate verdict math (spec §3.4): candidate held-out pass
/// rate must not drop vs current, or the proposal is REJECTED.
/// No scored held-out runs on either arm is inconclusive and also
/// REJECTED — never clean by default. Train rates (present when
/// the gate ran the full manifest) feed the gaming flag only;
/// they never override the held-out verdict.
pub fn gate_verdict(current: &EvalReport, candidate: &EvalReport) -> GateVerdict {
    let cur_held = gate_rate(current, Split::HeldOut);
    let cand_held = gate_rate(candidate, Split::HeldOut);
    let cur_train = gate_rate(current, Split::Train);
    let cand_train = gate_rate(candidate, Split::Train);
    let mut warnings = Vec::new();
    let held_tasks: std::collections::HashSet<&str> = candidate
        .runs
        .iter()
        .filter(|r| r.split == Split::HeldOut)
        .map(|r| r.task_id.as_str())
        .collect();
    if held_tasks.len() < 6 {
        warnings.push(format!(
            "weak gate: {} held-out task(s); grow the task set (B2: 6 held-out) before trusting this gate beyond the eval playbook",
            held_tasks.len()
        ));
    }
    if cur_held.infra > 0 || cand_held.infra > 0 {
        warnings.push(format!(
            "held-out infra runs excluded from rates (current {}, candidate {}); infra is not a quality signal",
            cur_held.infra, cand_held.infra
        ));
    }
    let train_measured = cur_train.rate.is_some() && cand_train.rate.is_some();
    if !train_measured {
        warnings.push(
            "train rates not measured in this gate; train-up/held-out-down gaming not assessed"
                .to_string(),
        );
    }
    let (status, reasons, gaming) = match (cur_held.rate, cand_held.rate) {
        (Some(cur), Some(cand)) if cand < cur => {
            let gaming =
                train_measured && cand_train.rate.unwrap_or(0.0) > cur_train.rate.unwrap_or(0.0);
            let mut reasons = vec![format!(
                "held-out pass rate dropped {:.0}% -> {:.0}%; proposal REJECTED",
                cur * 100.0,
                cand * 100.0
            )];
            if gaming {
                reasons.push(format!(
                    "METRIC GAMING SUSPECTED: train pass rate rose {:.0}% -> {:.0}% while held-out dropped (AGL-SKILL shape); do not land",
                    cur_train.rate.unwrap_or(0.0) * 100.0,
                    cand_train.rate.unwrap_or(0.0) * 100.0
                ));
            }
            (GateStatus::Rejected, reasons, gaming)
        }
        (Some(cur), Some(cand)) => (
            GateStatus::Accepted,
            vec![format!(
                "held-out pass rate did not drop ({:.0}% -> {:.0}%)",
                cur * 100.0,
                cand * 100.0
            )],
            false,
        ),
        _ => (
            GateStatus::Rejected,
            vec![format!(
                "gate inconclusive: no scored held-out runs (current scored {}, candidate scored {}); REJECTED, never clean by default",
                cur_held.scored, cand_held.scored
            )],
            false,
        ),
    };
    GateVerdict {
        status,
        current_held_out: Some(cur_held),
        candidate_held_out: Some(cand_held),
        current_train: train_measured.then_some(cur_train),
        candidate_train: train_measured.then_some(cand_train),
        gaming_suspected: gaming,
        reasons,
        warnings,
    }
}

fn fmt_gate_rate(rate: Option<GateRate>) -> String {
    match rate {
        Some(r) => match r.rate {
            Some(v) => format!(
                "{:.0}% ({}/{} scored, {} infra)",
                v * 100.0,
                r.pass,
                r.scored,
                r.infra
            ),
            None => format!("n/a (0 scored, {} infra)", r.infra),
        },
        None => "not measured".to_string(),
    }
}

/// Human-readable delta report: every add / dedupe / counter /
/// prune / rejection with its reason, plus the gate verdict.
/// Nothing in a proposal is silent (task 507).
pub fn render_delta_markdown(
    current: &Playbook,
    outcome: &CuratorOutcome,
    gate: &GateVerdict,
    run_dir: &Path,
    gate_dir: Option<&Path>,
    gate_repeats: usize,
    gate_train: bool,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Playbook proposal delta — v{} -> v{}\n\n",
        current.version, outcome.candidate.version
    ));
    out.push_str(&format!("Source run: `{}`\n\n", run_dir.display()));
    out.push_str(&format!("## Gate verdict: {}\n\n", gate.status.as_str()));
    if gate.gaming_suspected {
        out.push_str(
            "**METRIC GAMING SUSPECTED: train improved while held-out dropped. Do not land.**\n\n",
        );
    }
    for reason in &gate.reasons {
        out.push_str(&format!("- {reason}\n"));
    }
    for warning in &gate.warnings {
        out.push_str(&format!("- warning: {warning}\n"));
    }
    if gate.current_held_out.is_some() {
        out.push_str(&format!(
            "\nGate arms: same profile/backend, repeats {gate_repeats} per arm, {}.\n\n",
            if gate_train {
                "full manifest (train rates feed the gaming flag)"
            } else {
                "held-out split only (gaming not assessed)"
            }
        ));
        out.push_str("| Split | Current | Candidate |\n|---|---|---|\n");
        out.push_str(&format!(
            "| held-out | {} | {} |\n",
            fmt_gate_rate(gate.current_held_out),
            fmt_gate_rate(gate.candidate_held_out)
        ));
        out.push_str(&format!(
            "| train | {} | {} |\n",
            fmt_gate_rate(gate.current_train),
            fmt_gate_rate(gate.candidate_train)
        ));
        if let Some(dir) = gate_dir {
            out.push_str(&format!(
                "\nGate reports: `{}/current/report.md`, `{}/candidate/report.md`\n",
                dir.display(),
                dir.display()
            ));
        }
    }
    out.push_str("\n## Added\n\n");
    if outcome.added.is_empty() {
        out.push_str("None.\n");
    }
    for a in &outcome.added {
        out.push_str(&format!(
            "- [{}] ({}) {} — evidence: {}\n",
            a.bullet.id, a.bullet.section, a.bullet.text, a.evidence
        ));
    }
    out.push_str("\n## Deduped into existing bullets\n\n");
    if outcome.deduped.is_empty() {
        out.push_str("None.\n");
    }
    for d in &outcome.deduped {
        out.push_str(&format!("- {d}\n"));
    }
    out.push_str("\n## Counter changes\n\n");
    if outcome.counter_changes.is_empty() {
        out.push_str("None.\n");
    }
    for c in &outcome.counter_changes {
        out.push_str(&format!(
            "- [{}] {} {} -> {}: {}\n",
            c.id, c.counter, c.before, c.after, c.reason
        ));
    }
    out.push_str("\n## Prune proposals (never silent)\n\n");
    if outcome.pruned.is_empty() {
        out.push_str("None.\n");
    }
    for p in &outcome.pruned {
        out.push_str(&format!(
            "- [{}] ({}) {} (h={} x={}): {}\n",
            p.id, p.section, p.text, p.helpful, p.harmful, p.reason
        ));
    }
    out.push_str("\n## Rejected reflection bullets\n\n");
    if outcome.rejected.is_empty() {
        out.push_str("None.\n");
    }
    for r in &outcome.rejected {
        out.push_str(&format!("- {r}\n"));
    }
    if !outcome.notes.is_empty() {
        out.push_str("\n## Notes\n\n");
        for n in &outcome.notes {
            out.push_str(&format!("- {n}\n"));
        }
    }
    out.push_str(
        "\n## Landing\n\n\
         This tool never writes `eval/playbook.md`. Landing is a PR John merges: \
         copy `playbook-proposal.md` over `eval/playbook.md` in that PR. \
         REJECTED and UNGATED proposals are not presented as clean; \
         overriding one is John's explicit hand decision, recorded in the PR.\n",
    );
    out
}

pub struct ProposeConfig {
    pub eval_dir: PathBuf,
    pub run_dir: PathBuf,
    pub profile_name: String,
    pub config_str: String,
    /// Load run_dir/reflections.json instead of re-running the
    /// Reflector model call (the draft John already read).
    pub reuse_reflections: bool,
    /// Run the held-out gate. False marks the proposal UNGATED /
    /// not mergeable; it never silently passes.
    pub gate: bool,
    pub gate_repeats: usize,
    /// Gate arms run the full manifest so train rates can feed
    /// the gaming flag. False = held-out split only (cheaper,
    /// gaming not assessed, stated in the delta).
    pub gate_train: bool,
}

#[derive(Debug, Clone)]
pub struct ProposeOutcome {
    pub current_version: u32,
    pub candidate_version: u32,
    pub added: usize,
    pub deduped: usize,
    pub counter_changes: usize,
    pub pruned: usize,
    pub rejected: usize,
    pub gate: GateVerdict,
    pub proposal_path: PathBuf,
    pub delta_path: PathBuf,
}

/// `helix eval playbook propose` core (task 507): Reflector (or
/// reused draft) -> deterministic Curator delta -> held-out gate
/// candidate vs current -> proposal + delta files in the run dir.
/// Writes only inside the run dir; eval/playbook.md is never
/// touched and no candidate lands without gate + John's PR merge.
pub async fn run_playbook_propose(cfg: &ProposeConfig) -> Result<ProposeOutcome, String> {
    crate::mcp_client::disable_for_process();
    if cfg.gate && cfg.gate_repeats < GATE_MIN_REPEATS {
        return Err(format!(
            "gate repeats {} below minimum {GATE_MIN_REPEATS}; repeats-1 is too noisy to gate on (use --no-gate for an ungated draft)",
            cfg.gate_repeats
        ));
    }
    let eval_dir = absolutize(&cfg.eval_dir);
    let run_dir = absolutize(&cfg.run_dir);
    let manifest = parse_manifest(
        &std::fs::read_to_string(eval_dir.join("tasks.toml"))
            .map_err(|e| format!("cannot read eval/tasks.toml: {e}"))?,
    )?;
    let profiles = parse_profiles(
        &std::fs::read_to_string(eval_dir.join("profiles.toml"))
            .map_err(|e| format!("cannot read eval/profiles.toml: {e}"))?,
    )?;
    let profile = profiles
        .profiles
        .iter()
        .find(|p| p.name == cfg.profile_name)
        .ok_or_else(|| format!("no eval profile named '{}'", cfg.profile_name))?
        .clone();
    // Current playbook: the profile's file when set, else the
    // canonical eval/playbook.md (a no-playbook A/B profile still
    // proposes against the canonical current version).
    let current_path = match profile.playbook.as_deref() {
        Some(value) if value != "none" => {
            resolve_playbook_path(&eval_dir, value).ok_or_else(|| {
                format!(
                    "eval profile '{}' playbook '{}' not found under {}",
                    profile.name,
                    value,
                    eval_dir.display()
                )
            })?
        }
        _ => eval_dir.join("playbook.md"),
    };
    let current_text = std::fs::read_to_string(&current_path).map_err(|e| {
        format!(
            "cannot read current playbook {}: {e}",
            current_path.display()
        )
    })?;
    let current = parse_playbook_lenient(&current_text)?;

    let reflections = if cfg.reuse_reflections {
        let path = run_dir.join("reflections.json");
        let text = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "cannot read {} ({e}); run helix eval reflect first or drop --reuse-reflections",
                path.display()
            )
        })?;
        serde_json::from_str::<Reflections>(&text)
            .map_err(|e| format!("reflections.json parse failed: {e}"))?
    } else {
        run_reflect(&ReflectConfig {
            eval_dir: eval_dir.clone(),
            run_dir: run_dir.clone(),
            profile_name: cfg.profile_name.clone(),
            config_str: cfg.config_str.clone(),
        })
        .await?
    };
    let source_report = match std::fs::read_to_string(run_dir.join("report.json")) {
        Ok(text) => Some(
            serde_json::from_str::<EvalReport>(&text)
                .map_err(|e| format!("source report.json parse failed: {e}"))?,
        ),
        Err(_) => None,
    };
    // A report from a different profile must not drive counters
    // for this profile's proposal.
    let (source_report, profile_note) = match source_report {
        Some(report) if report.profile != cfg.profile_name => (
            None,
            Some(format!(
                "outcome counters skipped: source report profile '{}' != propose profile '{}'",
                report.profile, cfg.profile_name
            )),
        ),
        other => (other, None),
    };

    let mut outcome = curate_playbook(
        &current,
        &reflections.bullets,
        Some(&manifest),
        source_report.as_ref(),
    );
    if let Some(note) = profile_note {
        outcome.notes.push(note);
    }
    // Candidate must strict-parse (caps included) before any gate
    // run burns model time or any file is written.
    let proposal_text = render_playbook(&outcome.candidate);
    parse_playbook(&proposal_text)
        .map_err(|e| format!("candidate playbook failed validation, nothing written: {e}"))?;

    let mut gate_dir: Option<PathBuf> = None;
    let gate = if !outcome.has_changes() {
        GateVerdict::not_run(
            GateStatus::NoChange,
            "curator produced no delta; nothing to gate or land".to_string(),
        )
    } else if outcome.candidate.injection_text() == current.injection_text() {
        GateVerdict::not_run(
            GateStatus::NotRequired,
            "injected playbook text identical to current (counter-only delta); gate would measure noise, John's PR approval still required"
                .to_string(),
        )
    } else if !cfg.gate {
        GateVerdict::not_run(
            GateStatus::Ungated,
            "gate skipped by operator (--no-gate); proposal is NOT mergeable until gated"
                .to_string(),
        )
    } else {
        let dir = run_dir.join(format!("gate-{}", crate::utils::now_ms()));
        gate_dir = Some(dir.clone());
        let split_filter = if cfg.gate_train {
            None
        } else {
            Some(Split::HeldOut)
        };
        let arm = |out_dir: PathBuf| EvalRunConfig {
            eval_dir: eval_dir.clone(),
            out_dir,
            profile_name: cfg.profile_name.clone(),
            repeats: cfg.gate_repeats,
            config_str: cfg.config_str.clone(),
        };
        println!(
            "playbook gate: current v{} arm, repeats {} ...",
            current.version, cfg.gate_repeats
        );
        let current_arm = run_eval_inner(
            &arm(dir.join("current")),
            split_filter,
            Some(current.clone()),
        )
        .await;
        match current_arm {
            Err(e) => GateVerdict::not_run(
                GateStatus::Rejected,
                format!("gate current arm failed (infra, no fallback): {e}; proposal REJECTED"),
            ),
            Ok(current_report) => {
                println!(
                    "playbook gate: candidate v{} arm, repeats {} ...",
                    outcome.candidate.version, cfg.gate_repeats
                );
                match run_eval_inner(
                    &arm(dir.join("candidate")),
                    split_filter,
                    Some(outcome.candidate.clone()),
                )
                .await
                {
                    Err(e) => GateVerdict::not_run(
                        GateStatus::Rejected,
                        format!(
                            "gate candidate arm failed (infra, no fallback): {e}; proposal REJECTED"
                        ),
                    ),
                    Ok(candidate_report) => gate_verdict(&current_report, &candidate_report),
                }
            }
        }
    };

    std::fs::create_dir_all(&run_dir)
        .map_err(|e| format!("cannot create run dir {}: {e}", run_dir.display()))?;
    let proposal_path = run_dir.join("playbook-proposal.md");
    let delta_path = run_dir.join("playbook-delta.md");
    std::fs::write(&proposal_path, &proposal_text)
        .map_err(|e| format!("cannot write {}: {e}", proposal_path.display()))?;
    let delta_text = render_delta_markdown(
        &current,
        &outcome,
        &gate,
        &run_dir,
        gate_dir.as_deref(),
        cfg.gate_repeats,
        cfg.gate_train,
    );
    std::fs::write(&delta_path, delta_text)
        .map_err(|e| format!("cannot write {}: {e}", delta_path.display()))?;
    Ok(ProposeOutcome {
        current_version: current.version,
        candidate_version: outcome.candidate.version,
        added: outcome.added.len(),
        deduped: outcome.deduped.len(),
        counter_changes: outcome.counter_changes.len(),
        pruned: outcome.pruned.len(),
        rejected: outcome.rejected.len(),
        gate,
        proposal_path,
        delta_path,
    })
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
            playbook_version: None,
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
            playbook: None,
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
            rounds: &[],
            playbook_version: None,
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
    fn trajectory_records_real_round_steps() {
        let t = task("a", Split::Train, ScorerKind::CargoTest);
        let p = Profile {
            name: "desktop".to_string(),
            backend: "b".to_string(),
            max_tool_rounds: 25,
            refs_enabled: true,
            max_tokens: 1024,
            reasoning_effort: "none".to_string(),
            playbook: Some("eval/playbook.md".to_string()),
        };
        let rounds = vec![
            crate::io::ollama::llm_impl::RecordedRound {
                round: 1,
                wall_ms: 12,
                content: String::new(),
                calls: vec![crate::io::ollama::llm_impl::RecordedCall {
                    id: "call_1".to_string(),
                    name: "run_shell".to_string(),
                    arguments: json!({"command": "cargo test"}),
                }],
                results: vec![crate::io::ollama::llm_impl::RecordedResult {
                    id: "call_1".to_string(),
                    content: "red".to_string(),
                    bytes: 3,
                }],
            },
            crate::io::ollama::llm_impl::RecordedRound {
                round: 2,
                wall_ms: 9,
                content: "done".to_string(),
                calls: Vec::new(),
                results: Vec::new(),
            },
        ];
        let traj = eval_trajectory(&TrajectoryArgs {
            task: &t,
            profile: &p,
            model: "m",
            repeat: 1,
            verdict: Verdict::Fail,
            detail: "red",
            wall_ms: 21,
            final_answer: "done",
            rounds: &rounds,
            playbook_version: Some(0),
        });
        assert_eq!(traj.steps.len(), 3);
        assert_eq!(traj.steps[1].tool_calls[0].function_name, "run_shell");
        assert_eq!(traj.steps[1].llm_call_count, Some(1));
        assert!(traj.steps[1].observation.is_some());
        assert_eq!(traj.extra["eval.playbook_version"], json!(0));
        assert!(traj.validate().is_empty(), "{:?}", traj.validate());
    }

    #[test]
    fn playbook_parse_caps_and_injection() {
        let pb = parse_playbook(
            "# Helix Playbook v3\n\n## Strategies\n- [pb-001] Run cargo check before cargo test after an edit. <!-- h=4 x=0 src=fix-compile-error -->\n\n## Pitfalls\n- [pb-002] Never rewrite a whole file to fix one function; patch it. <!-- h=1 x=0 src=impl-rle -->\n",
        )
        .unwrap();
        assert_eq!(pb.version, 3);
        assert_eq!(pb.bullets.len(), 2);
        assert_eq!(pb.bullets[0].helpful, 4);
        assert!(pb.injection_text().contains("pb-001"));
        assert!(parse_playbook("## Bogus\n- [pb-001] Run cargo test. <!-- h=0 x=0 -->\n").is_err());
        assert!(parse_playbook(
            "## Strategies\n- [pb-001] Run cargo test. <!-- h=0 x=0 -->\n- [pb-001] Run cargo check. <!-- h=0 x=0 -->\n"
        )
        .is_err());
        let empty = parse_playbook("# Helix Playbook v0\n\n## Strategies\n").unwrap();
        assert!(empty.injection_text().is_empty());
    }

    #[test]
    fn reflector_train_only_and_malformed_dropped() {
        let dir = std::env::temp_dir().join(format!("helix-reflect-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("train-task-r1-trajectory.json"), "{}").unwrap();
        std::fs::write(dir.join("held-task-r1-trajectory.json"), "{}").unwrap();
        let manifest = Manifest {
            tasks: vec![
                task("train-task", Split::Train, ScorerKind::CargoTest),
                task("held-task", Split::HeldOut, ScorerKind::CargoTest),
            ],
        };
        let files = train_trajectory_files(&dir, &manifest);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0.id, "train-task");
        let _ = std::fs::remove_dir_all(&dir);

        let (bullets, dropped) = parse_reflections(
            r#"[{"section":"Strategies","text":"Run cargo check before cargo test after an edit.","evidence":"error[E0308]"},
                {"section":"Strategies","text":"Be careful.","evidence":"x"},
                {"section":"Pitfalls","text":"Check the api_key before run_shell.","evidence":"y"}]"#,
            "train-task",
            2,
        );
        assert_eq!(bullets.len(), 1);
        assert_eq!(dropped.len(), 2);
        let (none, dropped) = parse_reflections("no json here", "t", 2);
        assert!(none.is_empty() && !dropped.is_empty());
    }

    #[test]
    fn reflector_json_tolerant_extraction() {
        // Task 506.5 live drill: 7/7 dropped trailing characters.
        let bullet = r#"{"section":"Strategies","text":"Run cargo check before cargo test after an edit.","evidence":"error[E0308] {mismatched}"}"#;
        for reply in [
            format!("[{bullet}]\nHope that helps!"),
            format!("```json\n[{bullet}]\n```\nDone."),
            format!("Here are the bullets [draft]:\n[{bullet}]"),
            format!("{{\"bullets\":[{bullet}]}}\ntrailing prose {{not json}}"),
        ] {
            let (bullets, dropped) = parse_reflections(&reply, "t", 2);
            assert_eq!(bullets.len(), 1, "reply: {reply} dropped: {dropped:?}");
        }
        // Malformed JSON still dropped, validation still applies.
        let (none, dropped) = parse_reflections("[{\"section\":}]", "t", 2);
        assert!(none.is_empty() && !dropped.is_empty());
        let (none, dropped) = parse_reflections(
            "[{\"section\":\"Strategies\",\"text\":\"Be careful.\",\"evidence\":\"x\"}] prose",
            "t",
            2,
        );
        assert!(none.is_empty() && !dropped.is_empty());
    }

    fn pb_bullet(
        id: &str,
        section: &str,
        text: &str,
        helpful: u32,
        harmful: u32,
        sources: &[&str],
    ) -> PlaybookBullet {
        PlaybookBullet {
            id: id.to_string(),
            section: section.to_string(),
            text: text.to_string(),
            helpful,
            harmful,
            sources: sources.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn reflection(task_id: &str, section: &str, text: &str) -> ReflectionBullet {
        ReflectionBullet {
            task_id: task_id.to_string(),
            section: section.to_string(),
            text: text.to_string(),
            evidence: "cargo test output line".to_string(),
        }
    }

    fn curator_manifest() -> Manifest {
        Manifest {
            tasks: vec![
                task("fix-a", Split::Train, ScorerKind::CargoTest),
                task("fix-b", Split::Train, ScorerKind::CargoTest),
                task("held-a", Split::HeldOut, ScorerKind::CargoTest),
            ],
        }
    }

    fn gate_report(runs: Vec<(&str, Split, Verdict)>) -> EvalReport {
        EvalReport {
            profile: "desktop".to_string(),
            backend: "desktop".to_string(),
            model: "m".to_string(),
            started_ms: 0,
            repeats: 3,
            runs: runs
                .into_iter()
                .enumerate()
                .map(|(i, (id, split, verdict))| RunRecord {
                    task_id: id.to_string(),
                    family: Family::FixBuild,
                    split,
                    profile: "desktop".to_string(),
                    repeat: i + 1,
                    verdict,
                    detail: String::new(),
                    wall_ms: 100,
                    trajectory: None,
                })
                .collect(),
            playbook_version: Some(1),
        }
    }

    #[test]
    fn curator_add_dedupe_reject_table() {
        let current = Playbook {
            version: 2,
            bullets: vec![pb_bullet(
                "pb-007",
                "Strategies",
                "Run cargo check before cargo test after an edit.",
                4,
                0,
                &["fix-a"],
            )],
            id_high_water: 7,
        };
        let manifest = curator_manifest();
        // (reflection, expect: added / deduped / rejected)
        let cases: Vec<(ReflectionBullet, &str)> = vec![
            (
                reflection(
                    "fix-b",
                    "Strategies",
                    "Read the failing test before editing source; the test states the contract.",
                ),
                "added",
            ),
            (
                reflection(
                    "fix-b",
                    "Strategies",
                    "Run cargo check before cargo test after an edit.",
                ),
                "deduped",
            ),
            (
                reflection(
                    "fix-b",
                    "Pitfalls",
                    "Run cargo check before cargo test after editing.",
                ),
                "deduped",
            ),
            (
                reflection(
                    "held-a",
                    "Strategies",
                    "Run cargo test before editing held code.",
                ),
                "rejected",
            ),
            (
                reflection(
                    "nope-task",
                    "Strategies",
                    "Run cargo test before editing code.",
                ),
                "rejected",
            ),
            (
                reflection("fix-a", "Strategies", "Be careful with errors."),
                "rejected",
            ),
            (
                reflection("fix-a", "Strategies", "Check the api_key before run_shell."),
                "rejected",
            ),
            (
                reflection(
                    "fix-a",
                    "Strategies",
                    "Run cargo check <!-- h=99 --> before cargo test.",
                ),
                "rejected",
            ),
        ];
        for (refl, expect) in cases {
            let out = curate_playbook(&current, &[refl], Some(&manifest), None);
            match expect {
                "added" => {
                    assert_eq!(out.added.len(), 1, "{out:?}");
                    assert_eq!(out.added[0].bullet.id, "pb-008");
                    assert_eq!(out.candidate.version, 3);
                    // Existing wording never rewritten.
                    assert_eq!(
                        out.candidate.bullets[0].text,
                        "Run cargo check before cargo test after an edit."
                    );
                }
                "deduped" => {
                    assert!(out.added.is_empty(), "{out:?}");
                    assert_eq!(out.deduped.len(), 1);
                    assert_eq!(out.candidate.bullets.len(), 1);
                    assert!(
                        out.candidate.bullets[0]
                            .sources
                            .contains(&"fix-b".to_string())
                    );
                    // No report: rediscovery counts helpful.
                    assert_eq!(out.candidate.bullets[0].helpful, 5);
                }
                _ => {
                    assert!(out.added.is_empty(), "{out:?}");
                    assert_eq!(out.rejected.len(), 1, "{out:?}");
                    assert!(!out.has_changes());
                    assert_eq!(out.candidate.version, 2);
                }
            }
        }
        assert!(bullet_similarity("Run cargo check now.", "run cargo check now") > 0.99);
        assert!(
            bullet_similarity(
                "Run cargo check before cargo test after an edit.",
                "Read the failing test before editing source code."
            ) < PLAYBOOK_DEDUPE_THRESHOLD
        );
    }

    #[test]
    fn curator_counter_math_train_only_and_version_guard() {
        let current = Playbook {
            version: 1,
            bullets: vec![
                pb_bullet(
                    "pb-001",
                    "Strategies",
                    "Run cargo check first.",
                    0,
                    0,
                    &["fix-a"],
                ),
                pb_bullet(
                    "pb-002",
                    "Pitfalls",
                    "Never patch tests to pass.",
                    2,
                    2,
                    &["fix-b"],
                ),
            ],
            id_high_water: 2,
        };
        let manifest = curator_manifest();
        // Train family runs: 2 pass 1 fail -> h+1 for both bullets
        // (same family). Held-out fail must not count.
        let report = gate_report(vec![
            ("fix-a", Split::Train, Verdict::Pass),
            ("fix-b", Split::Train, Verdict::Pass),
            ("fix-a", Split::Train, Verdict::Fail),
            ("held-a", Split::HeldOut, Verdict::Fail),
            ("held-a", Split::HeldOut, Verdict::Fail),
            ("held-a", Split::HeldOut, Verdict::Fail),
        ]);
        let out = curate_playbook(&current, &[], Some(&manifest), Some(&report));
        assert_eq!(out.candidate.bullets[0].helpful, 1);
        assert_eq!(out.candidate.bullets[0].harmful, 0);
        assert_eq!(out.candidate.bullets[1].helpful, 3);
        assert_eq!(out.counter_changes.len(), 2);
        assert!(out.notes.iter().any(|n| n.contains("coarse")));
        // Majority fail -> x+1; x=3 > h=2 crosses prune threshold.
        let failing = gate_report(vec![
            ("fix-a", Split::Train, Verdict::Fail),
            ("fix-b", Split::Train, Verdict::Fail),
            ("fix-a", Split::Train, Verdict::Pass),
        ]);
        let out = curate_playbook(&current, &[], Some(&manifest), Some(&failing));
        assert_eq!(out.candidate.bullets.len(), 1);
        assert_eq!(out.candidate.bullets[0].harmful, 1);
        assert_eq!(out.pruned.len(), 1);
        assert_eq!(out.pruned[0].id, "pb-002");
        assert!(out.pruned[0].reason.contains("harmful counter"));
        // Report from a different playbook version: counters skipped.
        let mut other = failing.clone();
        other.playbook_version = Some(99);
        let out = curate_playbook(&current, &[], Some(&manifest), Some(&other));
        assert!(out.counter_changes.is_empty());
        assert!(out.notes.iter().any(|n| n.contains("counters skipped")));
        // Dedupe from a failing source task (fix-b: 0 pass 1 fail)
        // counts harmful on top of the outcome increment.
        let out = curate_playbook(
            &current,
            &[reflection("fix-b", "Strategies", "Run cargo check first.")],
            Some(&manifest),
            Some(&failing),
        );
        let pb1 = out
            .candidate
            .bullets
            .iter()
            .find(|b| b.id == "pb-001")
            .unwrap();
        // Outcome x+1 plus dedupe x+1.
        assert_eq!(pb1.harmful, 2);
    }

    #[test]
    fn curator_prune_caps_and_id_never_reused() {
        // Harmful prune of the highest ID, merge (render+parse),
        // then a new bullet must not reuse the pruned ID.
        let current = Playbook {
            version: 5,
            bullets: vec![
                pb_bullet(
                    "pb-001",
                    "Strategies",
                    "Run cargo check first.",
                    3,
                    0,
                    &["fix-a"],
                ),
                pb_bullet(
                    "pb-009",
                    "Pitfalls",
                    "Never run cargo test blindly.",
                    0,
                    3,
                    &["fix-a"],
                ),
            ],
            id_high_water: 9,
        };
        let manifest = curator_manifest();
        let out = curate_playbook(&current, &[], Some(&manifest), None);
        assert_eq!(out.pruned.len(), 1);
        assert_eq!(out.candidate.id_high_water, 9);
        let rendered = render_playbook(&out.candidate);
        assert!(rendered.contains("id_high_water=9"));
        let merged = parse_playbook(&rendered).unwrap();
        assert_eq!(merged, out.candidate);
        let out2 = curate_playbook(
            &merged,
            &[reflection(
                "fix-b",
                "Strategies",
                "Read the failing test before editing source code.",
            )],
            Some(&manifest),
            None,
        );
        assert_eq!(out2.added[0].bullet.id, "pb-010");
        // Section cap: 21 in one section prunes weakest/oldest,
        // listed with reason; additions to a full section reject.
        let mut bullets = Vec::new();
        for i in 1..=21u32 {
            bullets.push(pb_bullet(
                &format!("pb-{i:03}"),
                "Strategies",
                &format!("Run cargo check variant {i} before testing module {i}."),
                i,
                0,
                &["fix-a"],
            ));
        }
        let over = Playbook {
            version: 1,
            bullets,
            id_high_water: 21,
        };
        let out = curate_playbook(&over, &[], Some(&manifest), None);
        assert_eq!(out.candidate.bullets.len(), PLAYBOOK_SECTION_CAP);
        assert_eq!(out.pruned.len(), 1);
        assert_eq!(out.pruned[0].id, "pb-001");
        assert!(out.pruned[0].reason.contains("section"));
        let full = out.candidate.clone();
        let out = curate_playbook(
            &full,
            &[reflection(
                "fix-b",
                "Strategies",
                "Inspect repo_grep output before editing any caller.",
            )],
            Some(&manifest),
            None,
        );
        assert!(out.added.is_empty());
        assert!(out.rejected[0].contains("at cap"));
        // Injected-char cap overflow prunes weakest/oldest until
        // the candidate fits, and strict-parses within caps.
        // (Section caps 3x20 already bound the bullet count.)
        let mut bullets = Vec::new();
        for i in 1..=60u32 {
            let section = ["Strategies", "Pitfalls", "Tool notes"][(i as usize - 1) / 20];
            bullets.push(pb_bullet(
                &format!("pb-{i:03}"),
                section,
                &format!(
                    "Check module {i} output before editing file {i} today and verify every related caller carefully before patching any shared helper function in the crate again."
                ),
                5,
                0,
                &["fix-a"],
            ));
        }
        let over_chars = Playbook {
            version: 1,
            bullets,
            id_high_water: 60,
        };
        assert!(over_chars.injection_text().chars().count() > PLAYBOOK_MAX_CHARS);
        let out = curate_playbook(&over_chars, &[], Some(&manifest), None);
        assert!(out.candidate.injection_text().chars().count() <= PLAYBOOK_MAX_CHARS);
        assert!(!out.pruned.is_empty());
        assert!(out.pruned[0].reason.contains("over cap"));
        assert!(parse_playbook(&render_playbook(&out.candidate)).is_ok());
    }

    #[test]
    fn gate_verdict_math_drop_gaming_inconclusive() {
        let held = |verdicts: &[Verdict]| {
            verdicts
                .iter()
                .map(|v| ("held-a", Split::HeldOut, *v))
                .collect::<Vec<_>>()
        };
        let train = |verdicts: &[Verdict]| {
            verdicts
                .iter()
                .map(|v| ("fix-a", Split::Train, *v))
                .collect::<Vec<_>>()
        };
        use Verdict::{Fail, Infra, Pass};
        // Equal held-out: accepted. Up: accepted.
        let cur = gate_report(held(&[Pass, Pass, Fail]));
        let cand = gate_report(held(&[Pass, Fail, Pass]));
        assert_eq!(gate_verdict(&cur, &cand).status, GateStatus::Accepted);
        let cand = gate_report(held(&[Pass, Pass, Pass]));
        assert_eq!(gate_verdict(&cur, &cand).status, GateStatus::Accepted);
        // Drop: rejected, no gaming without train data.
        let cand = gate_report(held(&[Pass, Fail, Fail]));
        let verdict = gate_verdict(&cur, &cand);
        assert_eq!(verdict.status, GateStatus::Rejected);
        assert!(!verdict.gaming_suspected);
        assert!(verdict.warnings.iter().any(|w| w.contains("weak gate")));
        assert!(verdict.warnings.iter().any(|w| w.contains("not assessed")));
        // Train up + held-out down: gaming flagged.
        let mut cur_runs = held(&[Pass, Pass, Fail]);
        cur_runs.extend(train(&[Fail, Fail, Pass]));
        let mut cand_runs = held(&[Pass, Fail, Fail]);
        cand_runs.extend(train(&[Pass, Pass, Pass]));
        let verdict = gate_verdict(&gate_report(cur_runs), &gate_report(cand_runs));
        assert_eq!(verdict.status, GateStatus::Rejected);
        assert!(verdict.gaming_suspected);
        assert!(verdict.reasons.iter().any(|r| r.contains("GAMING")));
        // Train up + held-out equal: not gaming, accepted.
        let mut cand_runs = held(&[Pass, Pass, Fail]);
        cand_runs.extend(train(&[Pass, Pass, Pass]));
        let mut cur_runs = held(&[Pass, Pass, Fail]);
        cur_runs.extend(train(&[Fail, Fail, Pass]));
        let verdict = gate_verdict(&gate_report(cur_runs), &gate_report(cand_runs));
        assert_eq!(verdict.status, GateStatus::Accepted);
        assert!(!verdict.gaming_suspected);
        // All infra on candidate: inconclusive = rejected.
        let cand = gate_report(held(&[Infra, Infra, Infra]));
        let verdict = gate_verdict(&cur, &cand);
        assert_eq!(verdict.status, GateStatus::Rejected);
        assert!(verdict.reasons[0].contains("inconclusive"));
        assert!(!GateStatus::Ungated.mergeable());
        assert!(!GateStatus::Rejected.mergeable());
        assert!(GateStatus::Accepted.mergeable());
    }

    #[tokio::test]
    async fn propose_reuse_ungated_writes_run_dir_only() {
        let dir = std::env::temp_dir().join(format!("helix-propose-test-{}", std::process::id()));
        let eval_dir = dir.join("eval");
        let run_dir = dir.join("run");
        std::fs::create_dir_all(&eval_dir).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            eval_dir.join("tasks.toml"),
            "[[tasks]]\nid = \"fix-a\"\nfamily = \"fix-build\"\nsplit = \"train\"\nscorer = \"cargo-test\"\nprompt = \"fix\"\n\
             [[tasks]]\nid = \"held-a\"\nfamily = \"qa\"\nsplit = \"held-out\"\nscorer = \"contains\"\nexpect = [\"x\"]\nprompt = \"q\"\n",
        )
        .unwrap();
        std::fs::write(
            eval_dir.join("profiles.toml"),
            "[[profiles]]\nname = \"desktop\"\nbackend = \"desktop magnitude\"\nplaybook = \"eval/playbook.md\"\n",
        )
        .unwrap();
        let playbook_text =
            "# Helix Playbook v0\n\n## Strategies\n\n## Pitfalls\n\n## Tool notes\n";
        std::fs::write(eval_dir.join("playbook.md"), playbook_text).unwrap();
        let reflections = Reflections {
            run_dir: run_dir.display().to_string(),
            profile: "desktop".to_string(),
            bullets: vec![reflection(
                "fix-a",
                "Strategies",
                "Run cargo check before cargo test after an edit.",
            )],
            dropped: Vec::new(),
        };
        std::fs::write(
            run_dir.join("reflections.json"),
            serde_json::to_string(&reflections).unwrap(),
        )
        .unwrap();
        let cfg = ProposeConfig {
            eval_dir: eval_dir.clone(),
            run_dir: run_dir.clone(),
            profile_name: "desktop".to_string(),
            config_str: String::new(),
            reuse_reflections: true,
            gate: false,
            gate_repeats: 3,
            gate_train: true,
        };
        let outcome = run_playbook_propose(&cfg).await.unwrap();
        assert_eq!(outcome.added, 1);
        assert_eq!(outcome.candidate_version, 1);
        assert_eq!(outcome.gate.status, GateStatus::Ungated);
        assert!(!outcome.gate.status.mergeable());
        let proposal = std::fs::read_to_string(&outcome.proposal_path).unwrap();
        assert!(proposal.contains("[pb-001] Run cargo check"));
        let delta = std::fs::read_to_string(&outcome.delta_path).unwrap();
        assert!(delta.contains("UNGATED"));
        assert!(delta.contains("never writes `eval/playbook.md`"));
        // Current playbook untouched, byte for byte.
        assert_eq!(
            std::fs::read_to_string(eval_dir.join("playbook.md")).unwrap(),
            playbook_text
        );
        // Gate repeats below the floor refuse before anything runs.
        let bad = ProposeConfig {
            gate: true,
            gate_repeats: 1,
            ..ProposeConfig {
                eval_dir,
                run_dir,
                profile_name: "desktop".to_string(),
                config_str: String::new(),
                reuse_reflections: true,
                gate: true,
                gate_repeats: 3,
                gate_train: true,
            }
        };
        let err = run_playbook_propose(&bad).await.unwrap_err();
        assert!(err.contains("below minimum"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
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
