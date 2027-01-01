//! Agent pillars phase 1 (tasks 467-469): goals hierarchy, self-model
//! introspection (secret-redacted), and trust/reputation scores.
//!
//! Pure, deterministic state logic: no LLM, no network, no filesystem.
//! Callers (reasoning cycle, Rook, router) feed outcomes in and read
//! priorities/scores out. Persistence is the caller's job via serde.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ---------- 467: goals / intent hierarchy ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Done,
    Dropped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Goal {
    pub id: u64,
    pub title: String,
    /// Parent goal id; `None` = mission-level goal.
    pub parent: Option<u64>,
    /// 0 (lowest) ..= 100 (highest). Children inherit a floor from parent.
    pub priority: u8,
    pub status: GoalStatus,
    /// What Rook/crew should do when idle and this is the top goal.
    pub idle_drive: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct GoalStore {
    goals: Vec<Goal>,
    next_id: u64,
}

impl GoalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(
        &mut self,
        title: impl Into<String>,
        parent: Option<u64>,
        priority: u8,
        idle_drive: impl Into<String>,
    ) -> Result<u64, String> {
        if let Some(p) = parent
            && !self.goals.iter().any(|g| g.id == p)
        {
            return Err(format!("parent goal {p} does not exist"));
        }
        self.next_id += 1;
        let id = self.next_id;
        self.goals.push(Goal {
            id,
            title: title.into(),
            parent,
            priority: priority.min(100),
            status: GoalStatus::Active,
            idle_drive: idle_drive.into(),
        });
        Ok(id)
    }

    pub fn set_status(&mut self, id: u64, status: GoalStatus) -> bool {
        match self.goals.iter_mut().find(|g| g.id == id) {
            Some(g) => {
                g.status = status;
                true
            }
            None => false,
        }
    }

    /// Effective priority: own priority, floored by half the parent's
    /// effective priority (a child of a mission goal still matters).
    pub fn effective_priority(&self, id: u64) -> u8 {
        let Some(g) = self.goals.iter().find(|g| g.id == id) else {
            return 0;
        };
        match g.parent {
            Some(p) => g.priority.max(self.effective_priority(p) / 2),
            None => g.priority,
        }
    }

    /// Active goals, highest effective priority first (ties: oldest first).
    pub fn active_ranked(&self) -> Vec<&Goal> {
        let mut active: Vec<&Goal> = self
            .goals
            .iter()
            .filter(|g| g.status == GoalStatus::Active)
            .collect();
        active.sort_by(|a, b| {
            self.effective_priority(b.id)
                .cmp(&self.effective_priority(a.id))
                .then(a.id.cmp(&b.id))
        });
        active
    }

    /// Idle drive of the top active goal, if any.
    pub fn idle_drive(&self) -> Option<&str> {
        self.active_ranked()
            .first()
            .map(|g| g.idle_drive.as_str())
            .filter(|s| !s.is_empty())
    }
}

// ---------- 468: self-model introspection ----------

/// One capability Helix claims about itself. `available` must be set from
/// real wiring (config read + caller exists), never aspirational.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capability {
    pub name: String,
    pub available: bool,
    pub limit: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SelfModel {
    pub version: String,
    pub backends: Vec<String>,
    pub capabilities: Vec<Capability>,
    /// Config keys present, values NEVER included for secret-shaped keys.
    pub config_summary: BTreeMap<String, String>,
}

const SECRET_HINTS: [&str; 8] = [
    "key",
    "token",
    "secret",
    "password",
    "passwd",
    "auth",
    "credential",
    "private",
];

pub fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    SECRET_HINTS.iter().any(|h| k.contains(h))
}

impl SelfModel {
    /// Build a config summary from raw key/value pairs, redacting any
    /// secret-shaped key's value and truncating long values.
    pub fn summarize_config(pairs: &[(String, String)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| {
                let value = if is_secret_key(k) {
                    if v.is_empty() {
                        "<unset>".to_string()
                    } else {
                        "<redacted:set>".to_string()
                    }
                } else if v.chars().count() > 80 {
                    format!("{}...", v.chars().take(80).collect::<String>())
                } else {
                    v.clone()
                };
                (k.clone(), value)
            })
            .collect()
    }

    pub fn can(&self, capability: &str) -> bool {
        self.capabilities
            .iter()
            .any(|c| c.name == capability && c.available)
    }

    /// Plain-text introspection answer; contains no secret values by
    /// construction (config_summary is pre-redacted).
    pub fn describe(&self) -> String {
        let caps: Vec<String> = self
            .capabilities
            .iter()
            .map(|c| {
                format!(
                    "{}={}{}",
                    c.name,
                    if c.available { "yes" } else { "no" },
                    if c.limit.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", c.limit)
                    }
                )
            })
            .collect();
        format!(
            "Helix {} backends=[{}] capabilities=[{}]",
            self.version,
            self.backends.join(","),
            caps.join(", ")
        )
    }
}

// ---------- 469: trust / reputation ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Failure,
    /// Finished but evidence weak / verifier unsure.
    Uncertain,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrustRecord {
    pub successes: u64,
    pub failures: u64,
    pub uncertain: u64,
}

impl TrustRecord {
    /// Beta(2,2)-smoothed success rate in 0..=1; uncertain counts half.
    pub fn score(&self) -> f64 {
        let s = self.successes as f64 + 0.5 * self.uncertain as f64;
        let n = (self.successes + self.failures + self.uncertain) as f64;
        (s + 2.0) / (n + 4.0)
    }
    pub fn samples(&self) -> u64 {
        self.successes + self.failures + self.uncertain
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TrustStore {
    records: BTreeMap<String, TrustRecord>,
}

impl TrustStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, subject: &str, outcome: Outcome) {
        let r = self.records.entry(subject.to_string()).or_default();
        match outcome {
            Outcome::Success => r.successes += 1,
            Outcome::Failure => r.failures += 1,
            Outcome::Uncertain => r.uncertain += 1,
        }
    }

    pub fn score(&self, subject: &str) -> f64 {
        self.records.get(subject).map_or(0.5, |r| r.score())
    }

    /// Rank candidates best-first; unknown subjects score neutral 0.5.
    /// Routing hint only — never a hard gate (new agents must get work).
    pub fn rank<'a>(&self, candidates: &[&'a str]) -> Vec<&'a str> {
        let mut ranked: Vec<&str> = candidates.to_vec();
        ranked.sort_by(|a, b| {
            self.score(b)
                .partial_cmp(&self.score(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        ranked
    }
}

// ---------- 470: curiosity / exploration budget ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuriosityBudget {
    pub daily_cap: u32,
    pub spent_today: u32,
    pub day_key: String,
}

impl CuriosityBudget {
    pub fn new(daily_cap: u32, day_key: impl Into<String>) -> Self {
        Self {
            daily_cap,
            spent_today: 0,
            day_key: day_key.into(),
        }
    }
    /// Spend one exploration unit; resets on a new day. False = capped.
    pub fn spend(&mut self, day_key: &str, novelty: f64) -> bool {
        if day_key != self.day_key {
            self.day_key = day_key.to_string();
            self.spent_today = 0;
        }
        if novelty < 0.3 || self.spent_today >= self.daily_cap {
            return false;
        }
        self.spent_today += 1;
        true
    }
}

// ---------- 471: time / deadline / staleness ----------

pub fn urgency(deadline_unix: i64, now_unix: i64) -> f64 {
    let remaining = deadline_unix - now_unix;
    if remaining <= 0 {
        1.0
    } else if remaining >= 7 * 24 * 3600 {
        0.0
    } else {
        1.0 - (remaining as f64 / (7.0 * 24.0 * 3600.0))
    }
}

/// Freshness decay: 1.0 fresh, halving every half_life_secs.
pub fn freshness(age_secs: i64, half_life_secs: i64) -> f64 {
    if age_secs <= 0 {
        return 1.0;
    }
    if half_life_secs <= 0 {
        return 0.0;
    }
    0.5_f64.powf(age_secs as f64 / half_life_secs as f64)
}

pub fn is_stale(age_secs: i64, half_life_secs: i64, threshold: f64) -> bool {
    freshness(age_secs, half_life_secs) < threshold
}

// ---------- 472: structured crew protocol ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrewMessageKind {
    Assign,
    Report,
    Escalate,
    Question,
    Answer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrewMessage {
    pub kind: CrewMessageKind,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub evidence: Vec<String>,
    pub assignment_id: Option<u64>,
}

impl CrewMessage {
    /// Reports and escalations must carry evidence; assignments need a
    /// named owner. Returns Err with reason when malformed.
    pub fn validate(&self) -> Result<(), String> {
        if self.from.is_empty() || self.to.is_empty() || self.subject.is_empty() {
            return Err("from/to/subject required".into());
        }
        match self.kind {
            CrewMessageKind::Report | CrewMessageKind::Escalate if self.evidence.is_empty() => {
                Err("report/escalate requires evidence".into())
            }
            CrewMessageKind::Assign if self.assignment_id.is_none() => {
                Err("assign requires assignment_id".into())
            }
            _ => Ok(()),
        }
    }
}

// ---------- 473: recovery / rollback checkpoints ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: u64,
    pub label: String,
    pub snapshot_json: String,
    pub created_unix: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CheckpointStore {
    checkpoints: Vec<Checkpoint>,
    next_id: u64,
    pub cap: usize,
}

impl CheckpointStore {
    pub fn new(cap: usize) -> Self {
        Self {
            checkpoints: Vec::new(),
            next_id: 0,
            cap: cap.max(1),
        }
    }
    pub fn save(
        &mut self,
        label: impl Into<String>,
        snapshot_json: impl Into<String>,
        now_unix: i64,
    ) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.checkpoints.push(Checkpoint {
            id,
            label: label.into(),
            snapshot_json: snapshot_json.into(),
            created_unix: now_unix,
        });
        while self.checkpoints.len() > self.cap {
            self.checkpoints.remove(0);
        }
        id
    }
    /// Rollback target by id, or latest when id is None.
    pub fn rollback(&self, id: Option<u64>) -> Option<&Checkpoint> {
        match id {
            Some(want) => self.checkpoints.iter().find(|c| c.id == want),
            None => self.checkpoints.last(),
        }
    }
}

// ---------- 474: machine-checked constitution ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Merge,
    PushMaster,
    RestartLive,
    SendEmail,
    SpendMoney,
    DeleteFiles,
    ReadOnly,
    AssignWork,
    DraftProposal,
}

impl ActionKind {
    /// Short label for audit logs and blocked-result text (task 510).
    pub fn label(self) -> &'static str {
        match self {
            ActionKind::Merge => "merge",
            ActionKind::PushMaster => "push-master",
            ActionKind::RestartLive => "restart-live",
            ActionKind::SendEmail => "send",
            ActionKind::SpendMoney => "spend",
            ActionKind::DeleteFiles => "delete",
            ActionKind::ReadOnly => "read-only",
            ActionKind::AssignWork => "assign-work",
            ActionKind::DraftProposal => "draft-proposal",
        }
    }
}

/// House rules checked in code, not prompt: returns Err(rule) when the
/// action needs Johns explicit approval or is never allowed autonomously.
pub fn constitution_check(action: ActionKind, john_approved: bool) -> Result<(), &'static str> {
    match action {
        ActionKind::Merge | ActionKind::PushMaster => {
            if john_approved {
                Ok(())
            } else {
                Err("merge/master push is Johns tap")
            }
        }
        ActionKind::RestartLive
        | ActionKind::SendEmail
        | ActionKind::SpendMoney
        | ActionKind::DeleteFiles => {
            if john_approved {
                Ok(())
            } else {
                Err("needs Johns explicit approval")
            }
        }
        ActionKind::ReadOnly | ActionKind::AssignWork | ActionKind::DraftProposal => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goals_rank_by_effective_priority_with_parent_floor() {
        let mut s = GoalStore::new();
        let mission = s
            .add("Keep Helix reliable", None, 90, "check logs")
            .unwrap();
        let child = s.add("Fix log rotation", Some(mission), 10, "").unwrap();
        let other = s.add("Tidy docs", None, 40, "docs").unwrap();
        assert_eq!(s.effective_priority(child), 45);
        let ranked: Vec<u64> = s.active_ranked().iter().map(|g| g.id).collect();
        assert_eq!(ranked, vec![mission, child, other]);
        assert_eq!(s.idle_drive(), Some("check logs"));
        assert!(s.add("orphan", Some(999), 1, "").is_err());
        s.set_status(mission, GoalStatus::Done);
        assert_eq!(s.active_ranked()[0].id, child);
    }

    #[test]
    fn self_model_redacts_secrets() {
        let pairs = vec![
            ("web.auth_token".into(), "hunter2".into()),
            ("backends.desktop.api_key".into(), "sk-live".into()),
            ("web.port".into(), "8443".into()),
            ("empty_secret".into(), "".into()),
        ];
        let summary = SelfModel::summarize_config(&pairs);
        assert_eq!(summary["web.auth_token"], "<redacted:set>");
        assert_eq!(summary["backends.desktop.api_key"], "<redacted:set>");
        assert_eq!(summary["web.port"], "8443");
        assert_eq!(summary["empty_secret"], "<unset>");
        let model = SelfModel {
            version: "1.0".into(),
            backends: vec!["desktop".into()],
            capabilities: vec![Capability {
                name: "shell".into(),
                available: false,
                limit: "disabled in config".into(),
            }],
            config_summary: summary,
        };
        assert!(!model.can("shell"));
        assert!(!model.describe().contains("hunter2"));
    }

    #[test]
    fn trust_scores_smooth_and_rank() {
        let mut t = TrustStore::new();
        assert_eq!(t.score("unknown"), 0.5);
        for _ in 0..8 {
            t.record("vera", Outcome::Success);
        }
        for _ in 0..8 {
            t.record("lance", Outcome::Failure);
        }
        t.record("trace", Outcome::Uncertain);
        assert!(t.score("vera") > 0.8);
        assert!(t.score("lance") < 0.2);
        assert_eq!(
            t.rank(&["lance", "vera", "new"]),
            vec!["vera", "new", "lance"]
        );
    }
    #[test]
    fn curiosity_budget_caps_and_resets() {
        let mut b = CuriosityBudget::new(2, "2026-12-23");
        assert!(b.spend("2026-12-23", 0.9));
        assert!(!b.spend("2026-12-23", 0.1));
        assert!(b.spend("2026-12-23", 0.9));
        assert!(!b.spend("2026-12-23", 0.9));
        assert!(b.spend("2026-12-24", 0.9));
    }

    #[test]
    fn time_urgency_and_staleness() {
        assert_eq!(urgency(100, 200), 1.0);
        assert_eq!(urgency(10 * 24 * 3600, 0), 0.0);
        assert!(is_stale(10 * 3600, 3600, 0.1));
        assert!(!is_stale(60, 3600, 0.1));
    }

    #[test]
    fn crew_protocol_requires_evidence() {
        let bad = CrewMessage {
            kind: CrewMessageKind::Report,
            from: "vera".into(),
            to: "rook".into(),
            subject: "done".into(),
            evidence: vec![],
            assignment_id: Some(1),
        };
        assert!(bad.validate().is_err());
        let good = CrewMessage {
            evidence: vec!["test output".into()],
            ..bad
        };
        assert!(good.validate().is_ok());
    }

    #[test]
    fn checkpoints_rollback_and_cap() {
        let mut s = CheckpointStore::new(2);
        s.save("a", "{}", 1);
        let b = s.save("b", "{\"x\":1}", 2);
        s.save("c", "{}", 3);
        assert_eq!(s.rollback(None).unwrap().label, "c");
        assert_eq!(s.rollback(Some(b)).unwrap().label, "b");
        assert!(s.rollback(Some(1)).is_none());
    }

    #[test]
    fn constitution_gates_john_actions() {
        assert!(constitution_check(ActionKind::Merge, false).is_err());
        assert!(constitution_check(ActionKind::Merge, true).is_ok());
        assert!(constitution_check(ActionKind::DeleteFiles, false).is_err());
        assert!(constitution_check(ActionKind::AssignWork, false).is_ok());
    }
}
