//! Problem DAG (task 465, best-of-three Dec 23): checker-gated
//! decomposition. A problem breaks into subgoal nodes with
//! dependencies; a parent node closes only when every dependency
//! closed with evidence (children imply parent). Independent ready
//! nodes run in parallel as Rook mess-hall assignments; blind review
//! goes to a different crew member than the owner; a failed node
//! replans instead of looping. State checkpoints to JSON so a
//! restart resumes the problem, and caps bound nodes/attempts.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const MAX_NODES: usize = 64;
pub const MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NodeStatus {
    Pending,
    Assigned,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub title: String,
    pub owner: String,
    /// Nodes that must close with evidence before this one can.
    pub deps: Vec<String>,
    pub status: NodeStatus,
    pub evidence: Option<String>,
    /// Predict-then-test: what closing this node should prove.
    pub prediction: Option<String>,
    pub assignment_id: Option<u64>,
    pub attempts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProblemDag {
    pub problem: String,
    pub nodes: Vec<Node>,
}

impl ProblemDag {
    pub fn new(problem: &str, nodes: Vec<Node>) -> Result<Self, String> {
        let dag = Self {
            problem: problem.to_string(),
            nodes,
        };
        dag.validate()?;
        Ok(dag)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.nodes.len() > MAX_NODES {
            return Err(format!("problem DAG capped at {MAX_NODES} nodes"));
        }
        let ids: HashSet<&str> = self.nodes.iter().map(|n| n.id.as_str()).collect();
        if ids.len() != self.nodes.len() {
            return Err("duplicate node id".into());
        }
        for n in &self.nodes {
            for d in &n.deps {
                if !ids.contains(d.as_str()) {
                    return Err(format!("node {} depends on unknown {d}", n.id));
                }
                if d == &n.id {
                    return Err(format!("node {} depends on itself", n.id));
                }
            }
        }
        // Cycle check via DFS colors.
        let by_id: HashMap<&str, &Node> = self.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        fn visit<'a>(
            id: &'a str,
            by_id: &HashMap<&'a str, &'a Node>,
            state: &mut HashMap<&'a str, u8>,
        ) -> Result<(), String> {
            match state.get(id) {
                Some(1) => return Err(format!("dependency cycle at {id}")),
                Some(2) => return Ok(()),
                _ => {}
            }
            state.insert(id, 1);
            for d in &by_id[id].deps {
                visit(d, by_id, state)?;
            }
            state.insert(id, 2);
            Ok(())
        }
        let mut state = HashMap::new();
        for n in &self.nodes {
            visit(&n.id, &by_id, &mut state)?;
        }
        Ok(())
    }

    fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Pending nodes whose dependencies are all Done: parallel-ready.
    pub fn ready_nodes(&self) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|n| n.status == NodeStatus::Pending)
            .filter(|n| {
                n.deps.iter().all(|d| {
                    self.node(d)
                        .map(|x| x.status == NodeStatus::Done)
                        .unwrap_or(false)
                })
            })
            .map(|n| n.id.clone())
            .collect()
    }

    /// Assign every ready node via Rook ASSIGN in the mess hall,
    /// linking the tracked assignment id back to the node.
    pub fn assign_ready(&mut self) -> Vec<String> {
        let mut assigned = Vec::new();
        for id in self.ready_nodes() {
            let (owner, title, prediction) = {
                let n = self.node(&id).expect("ready node exists");
                (n.owner.clone(), n.title.clone(), n.prediction.clone())
            };
            let pred = prediction
                .map(|p| format!(" Prediction to test: {p}"))
                .unwrap_or_default();
            let text =
                format!("ASSIGN @{owner}: problem node {id}: {title}.{pred} Report evidence.");
            if crate::mess_hall::post("Colonel Rook", &text).is_ok() {
                let aid = crate::mess_hall::open_assignments()
                    .iter()
                    .filter(|a| a.owner == owner && a.task.contains(&format!("node {id}:")))
                    .map(|a| a.id)
                    .max();
                if let Some(n) = self.nodes.iter_mut().find(|n| n.id == id) {
                    n.status = NodeStatus::Assigned;
                    n.assignment_id = aid;
                    n.attempts += 1;
                }
                assigned.push(id);
            }
        }
        assigned
    }

    /// Checker gate: a node closes only with evidence, and only
    /// when every dependency already closed with evidence.
    pub fn complete_node(&mut self, id: &str, evidence: &str) -> Result<(), String> {
        if evidence.trim().is_empty() || !evidence.chars().any(|c| c.is_ascii_digit()) {
            return Err("node close needs evidence with a concrete result".into());
        }
        let deps = self
            .node(id)
            .ok_or_else(|| format!("unknown node {id}"))?
            .deps
            .clone();
        for d in &deps {
            let dep = self.node(d).expect("validated dep");
            if dep.status != NodeStatus::Done || dep.evidence.is_none() {
                return Err(format!(
                    "parent {id} cannot close: dependency {d} not done with evidence"
                ));
            }
        }
        let n = self.nodes.iter_mut().find(|n| n.id == id).expect("node");
        n.status = NodeStatus::Done;
        n.evidence = Some(evidence.to_string());
        Ok(())
    }

    /// Failed node replans: back to Pending under the attempt cap,
    /// or Failed for good at the cap. Dependents stay blocked.
    pub fn fail_node(&mut self, id: &str, reason: &str) -> Result<bool, String> {
        let n = self
            .nodes
            .iter_mut()
            .find(|n| n.id == id)
            .ok_or_else(|| format!("unknown node {id}"))?;
        n.evidence = Some(format!("failed: {reason}"));
        n.assignment_id = None;
        if n.attempts >= MAX_ATTEMPTS {
            n.status = NodeStatus::Failed;
            Ok(false)
        } else {
            n.status = NodeStatus::Pending;
            Ok(true)
        }
    }

    /// Blind review: assign verification to a crew member who is
    /// not the node owner and has not seen the owner's evidence.
    pub fn blind_review(&self, id: &str) -> Result<String, String> {
        let n = self.node(id).ok_or_else(|| format!("unknown node {id}"))?;
        if n.status != NodeStatus::Done {
            return Err("blind review only after node done".into());
        }
        let reviewer = crate::mess_hall::CREW
            .iter()
            .find(|c| **c != n.owner && **c != "Colonel Rook")
            .expect("crew has a reviewer");
        let text = format!(
            "ASSIGN @{reviewer}: blind review problem node {id}: independently verify: {}. Report evidence.",
            n.title
        );
        crate::mess_hall::post("Colonel Rook", &text)?;
        Ok(reviewer.to_string())
    }

    pub fn is_solved(&self) -> bool {
        !self.nodes.is_empty()
            && self
                .nodes
                .iter()
                .all(|n| n.status == NodeStatus::Done && n.evidence.is_some())
    }

    /// Checkpoint surviving restart: atomic JSON write.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap_or_default())?;
        std::fs::rename(&tmp, path)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let dag: Self = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        dag.validate()?;
        Ok(dag)
    }
}

pub fn node(id: &str, title: &str, owner: &str, deps: &[&str]) -> Node {
    Node {
        id: id.into(),
        title: title.into(),
        owner: owner.into(),
        deps: deps.iter().map(|d| d.to_string()).collect(),
        status: NodeStatus::Pending,
        evidence: None,
        prediction: None,
        assignment_id: None,
        attempts: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dag() -> ProblemDag {
        ProblemDag::new(
            "log growth",
            vec![
                node("a", "measure log sizes", "Sentinel", &[]),
                node("b", "find writer", "Corporal Vera", &[]),
                node("c", "fix rotation", "Sergeant Trace", &["a", "b"]),
            ],
        )
        .unwrap()
    }

    #[test]
    fn ready_parallel_and_parent_gate() {
        let mut d = dag();
        assert_eq!(d.ready_nodes(), vec!["a", "b"]);
        assert!(d.complete_node("c", "fixed, 0 errors").is_err());
        d.complete_node("a", "log is 42 MB").unwrap();
        assert!(d.complete_node("b", "no numbers here").is_err());
        d.complete_node("b", "writer pid 123").unwrap();
        assert_eq!(d.ready_nodes(), vec!["c"]);
        d.complete_node("c", "rotation on, 0 errors").unwrap();
        assert!(d.is_solved());
    }

    #[test]
    fn cycle_unknown_and_caps_rejected() {
        assert!(
            ProblemDag::new(
                "x",
                vec![
                    node("a", "t", "Sentinel", &["b"]),
                    node("b", "t", "Sentinel", &["a"])
                ]
            )
            .is_err()
        );
        assert!(ProblemDag::new("x", vec![node("a", "t", "Sentinel", &["zz"])]).is_err());
        let many: Vec<Node> = (0..=MAX_NODES)
            .map(|i| node(&format!("n{i}"), "t", "Sentinel", &[]))
            .collect();
        assert!(ProblemDag::new("x", many).is_err());
    }

    #[test]
    fn assign_fail_replan_and_checkpoint() {
        let mut d = dag();
        d.nodes[0].title = format!("measure widget {} sizes", crate::utils::now_ms());
        let assigned = d.assign_ready();
        assert_eq!(assigned.len(), 2);
        assert!(d.node("a").unwrap().assignment_id.is_some());
        assert!(d.fail_node("a", "tool down").unwrap());
        assert_eq!(d.node("a").unwrap().status, NodeStatus::Pending);
        let dir = std::env::temp_dir().join(format!("dag-{}", crate::utils::now_ms()));
        let path = dir.join("problem.json");
        d.save(&path).unwrap();
        let back = ProblemDag::load(&path).unwrap();
        assert_eq!(back.problem, "log growth");
        assert_eq!(back.nodes.len(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn blind_review_not_owner() {
        let mut d = dag();
        d.complete_node("a", "log 42 MB").unwrap();
        let reviewer = d.blind_review("a").unwrap();
        assert_ne!(reviewer, "Sentinel");
        assert!(d.blind_review("b").is_err());
    }
}

/// Fault-isolation path mode (John's method, Dec 23): break the
/// problem into pieces, remove parts known to work, follow the
/// path chain testing each link. Car no-start: fuel in tank ->
/// fuel pump running -> filter plugged -> high pressure pump ->
/// injector firing from ECM. Ordered chain, known-good links
/// eliminated, downstream not tested until upstream passes, first
/// failing link is the fault. Binary search halves long chains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LinkState {
    Untested,
    /// Verified good: eliminated, skipped.
    KnownGood,
    Passed,
    /// First failing link: the fault.
    Fault,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainLink {
    pub name: String,
    pub test_point: String,
    pub state: LinkState,
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultChain {
    pub problem: String,
    pub links: Vec<ChainLink>,
    pub binary_search: bool,
}

impl FaultChain {
    pub fn new(
        problem: &str,
        links: Vec<(&str, &str)>,
        binary_search: bool,
    ) -> Result<Self, String> {
        if links.is_empty() || links.len() > MAX_NODES {
            return Err(format!("fault chain needs 1..={MAX_NODES} links"));
        }
        Ok(Self {
            problem: problem.to_string(),
            binary_search,
            links: links
                .into_iter()
                .map(|(name, test_point)| ChainLink {
                    name: name.to_string(),
                    test_point: test_point.to_string(),
                    state: LinkState::Untested,
                    evidence: None,
                })
                .collect(),
        })
    }

    /// Eliminate a part known to work; it is never tested.
    pub fn mark_known_good(&mut self, name: &str, evidence: &str) -> Result<(), String> {
        let link = self
            .links
            .iter_mut()
            .find(|l| l.name == name)
            .ok_or_else(|| format!("unknown link {name}"))?;
        link.state = LinkState::KnownGood;
        link.evidence = Some(evidence.to_string());
        Ok(())
    }

    /// Next link to test. Linear: first untested after all upstream
    /// passed/known-good; a fault stops the chain. Binary search:
    /// midpoint of the untested span bounded by passed upstream and
    /// the first fault (or end).
    pub fn next_test(&self) -> Option<usize> {
        if self.fault().is_some() && !self.binary_search {
            return None;
        }
        let untested: Vec<usize> = self
            .links
            .iter()
            .enumerate()
            .filter(|(_, l)| l.state == LinkState::Untested)
            .map(|(i, _)| i)
            .collect();
        if untested.is_empty() {
            return None;
        }
        if self.binary_search && untested.len() > 2 {
            // Bounded span: after last passed/known-good, before
            // first fault. Midpoint of that span halves the chain.
            let lo = self
                .links
                .iter()
                .rposition(|l| matches!(l.state, LinkState::Passed | LinkState::KnownGood))
                .map(|i| i + 1)
                .unwrap_or(0);
            let hi = self
                .links
                .iter()
                .position(|l| l.state == LinkState::Fault)
                .unwrap_or(self.links.len());
            let span: Vec<usize> = untested
                .into_iter()
                .filter(|i| *i >= lo && *i < hi)
                .collect();
            if span.len() > 2 {
                return Some(span[span.len() / 2]);
            }
            return span.into_iter().next();
        }
        // Downstream waits for upstream.
        untested.into_iter().find(|&i| {
            self.links[..i]
                .iter()
                .all(|l| matches!(l.state, LinkState::Passed | LinkState::KnownGood))
        })
    }

    pub fn record_test(&mut self, idx: usize, passed: bool, evidence: &str) -> Result<(), String> {
        if evidence.trim().is_empty() || !evidence.chars().any(|c| c.is_ascii_digit()) {
            return Err("link test needs evidence with a concrete result".into());
        }
        let link = self
            .links
            .get_mut(idx)
            .ok_or_else(|| format!("no link {idx}"))?;
        link.state = if passed {
            LinkState::Passed
        } else {
            LinkState::Fault
        };
        link.evidence = Some(evidence.to_string());
        Ok(())
    }

    /// First failing link is the fault.
    pub fn fault(&self) -> Option<&ChainLink> {
        self.links.iter().find(|l| l.state == LinkState::Fault)
    }

    pub fn eliminated(&self) -> Vec<&str> {
        self.links
            .iter()
            .filter(|l| matches!(l.state, LinkState::KnownGood | LinkState::Passed))
            .map(|l| l.name.as_str())
            .collect()
    }

    /// Convert to a problem DAG: each link depends on the previous,
    /// known-good links pre-closed with their evidence.
    pub fn to_dag(&self, owner: &str) -> Result<ProblemDag, String> {
        let mut nodes = Vec::new();
        for (i, link) in self.links.iter().enumerate() {
            let deps: Vec<String> = if i == 0 {
                Vec::new()
            } else {
                vec![format!("link-{}", i - 1)]
            };
            let mut n = Node {
                id: format!("link-{i}"),
                title: format!("test {}: {}", link.name, link.test_point),
                owner: owner.to_string(),
                deps,
                status: NodeStatus::Pending,
                evidence: None,
                prediction: Some(format!("{} passes, fault is downstream", link.name)),
                assignment_id: None,
                attempts: 0,
            };
            if matches!(link.state, LinkState::KnownGood | LinkState::Passed) {
                n.status = NodeStatus::Done;
                n.evidence = link.evidence.clone();
            }
            nodes.push(n);
        }
        ProblemDag::new(&self.problem, nodes)
    }
}

#[cfg(test)]
mod chain_tests {
    use super::*;

    fn car() -> FaultChain {
        FaultChain::new(
            "car no-start",
            vec![
                ("fuel in tank", "gauge and cap check"),
                ("fuel pump running", "listen / pressure at rail"),
                ("filter plugged", "pressure drop across filter"),
                ("high pressure pump", "rail pressure spec"),
                ("injector firing from ECM", "noid light / scope"),
            ],
            false,
        )
        .unwrap()
    }

    #[test]
    fn follow_chain_first_fault_wins() {
        let mut c = car();
        c.mark_known_good("fuel in tank", "gauge 3/4, verified 2026-12-23")
            .unwrap();
        assert_eq!(c.next_test(), Some(1));
        c.record_test(1, true, "pump hums, 58 psi").unwrap();
        assert_eq!(c.next_test(), Some(2));
        c.record_test(2, false, "pressure drop 40 psi across filter")
            .unwrap();
        assert_eq!(c.fault().unwrap().name, "filter plugged");
        assert_eq!(c.next_test(), None);
        assert_eq!(c.eliminated(), vec!["fuel in tank", "fuel pump running"]);
    }

    #[test]
    fn binary_search_halves_long_chain() {
        let links: Vec<(String, String)> = (0..9)
            .map(|i| (format!("link{i}"), "test".to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = links
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut c = FaultChain::new("long chain", refs, true).unwrap();
        assert_eq!(c.next_test(), Some(4));
        c.record_test(4, true, "midpoint ok 12v").unwrap();
        assert_eq!(c.next_test(), Some(7));
    }

    #[test]
    fn chain_to_dag_known_good_preclosed() {
        let mut c = car();
        c.mark_known_good("fuel in tank", "gauge 3/4").unwrap();
        let dag = c.to_dag("Sentinel").unwrap();
        assert_eq!(dag.ready_nodes(), vec!["link-1"]);
        assert_eq!(dag.node("link-0").unwrap().status, NodeStatus::Done);
    }
}

/// Technique router (John, Dec 23): ask the LLM the best way to
/// solve this problem, keep the path flexible. Local LLM selects a
/// technique with rationale and confidence; deterministic rules are
/// the fallback when no LLM answer parses. Evidence stalling or a
/// failed node switches technique with the reason recorded, and
/// outcomes feed reliability compare / learning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Technique {
    FollowPath,
    HalfSplit,
    KnownGoodSwap,
    DivideConquer,
    Differential,
    FiveWhys,
    ReproduceFirst,
    OneVariable,
    WorkingBackwards,
    SimplestFirst,
}

impl Technique {
    pub fn name(&self) -> &'static str {
        match self {
            Self::FollowPath => "follow-path",
            Self::HalfSplit => "half-split",
            Self::KnownGoodSwap => "known-good-swap",
            Self::DivideConquer => "divide-conquer",
            Self::Differential => "differential",
            Self::FiveWhys => "five-whys",
            Self::ReproduceFirst => "reproduce-first",
            Self::OneVariable => "one-variable",
            Self::WorkingBackwards => "working-backwards",
            Self::SimplestFirst => "simplest-first",
        }
    }
    pub fn from_name(s: &str) -> Option<Self> {
        [
            Self::FollowPath,
            Self::HalfSplit,
            Self::KnownGoodSwap,
            Self::DivideConquer,
            Self::Differential,
            Self::FiveWhys,
            Self::ReproduceFirst,
            Self::OneVariable,
            Self::WorkingBackwards,
            Self::SimplestFirst,
        ]
        .into_iter()
        .find(|t| t.name() == s.trim().to_lowercase())
    }
}

#[derive(Debug, Default, Clone)]
pub struct ProblemSignals {
    pub has_ordered_chain: bool,
    pub chain_len: usize,
    pub known_good_available: bool,
    pub reproducible: bool,
    pub intermittent: bool,
    pub recent_change: bool,
    pub many_variables: bool,
    pub goal_clear: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TechniqueChoice {
    pub technique: Technique,
    pub rationale: String,
    pub confidence: f64,
    pub from_llm: bool,
}

/// Deterministic fallback rules, in priority order.
pub fn fallback_technique(s: &ProblemSignals) -> TechniqueChoice {
    let (technique, rationale) = if s.intermittent && !s.reproducible {
        (
            Technique::ReproduceFirst,
            "intermittent and not reproducible: capture it first",
        )
    } else if s.has_ordered_chain && s.chain_len >= 8 {
        (
            Technique::HalfSplit,
            "long ordered chain: binary search the path",
        )
    } else if s.has_ordered_chain {
        (
            Technique::FollowPath,
            "ordered chain: follow it link by link",
        )
    } else if s.known_good_available {
        (
            Technique::KnownGoodSwap,
            "known-good part available: swap and compare",
        )
    } else if s.recent_change {
        (
            Technique::Differential,
            "recent change: diff working vs broken",
        )
    } else if s.many_variables {
        (
            Technique::OneVariable,
            "many variables: change one at a time",
        )
    } else if s.goal_clear {
        (
            Technique::WorkingBackwards,
            "goal clear, path unclear: work backwards",
        )
    } else {
        (
            Technique::SimplestFirst,
            "no strong signal: simplest explanation first",
        )
    };
    TechniqueChoice {
        technique,
        rationale: rationale.to_string(),
        confidence: 0.5,
        from_llm: false,
    }
}

/// Prompt for the local LLM: ask the best way to solve this problem.
pub fn technique_prompt(problem: &str, signals: &ProblemSignals) -> String {
    format!(
        "Problem: {problem}\nSignals: ordered_chain={} chain_len={} known_good={} reproducible={} intermittent={} recent_change={} many_variables={} goal_clear={}\nPick ONE technique: follow-path, half-split, known-good-swap, divide-conquer, differential, five-whys, reproduce-first, one-variable, working-backwards, simplest-first. Reply strict JSON only: {{\"technique\":\"...\",\"rationale\":\"...\",\"confidence\":0.0}}",
        signals.has_ordered_chain,
        signals.chain_len,
        signals.known_good_available,
        signals.reproducible,
        signals.intermittent,
        signals.recent_change,
        signals.many_variables,
        signals.goal_clear
    )
}

/// Parse the LLM answer; anything unparseable falls back to rules.
pub fn parse_technique_choice(llm_text: &str, signals: &ProblemSignals) -> TechniqueChoice {
    let parsed = (|| {
        let start = llm_text.find('{')?;
        let end = llm_text.rfind('}')?;
        let v: serde_json::Value = serde_json::from_str(&llm_text[start..=end]).ok()?;
        let technique = Technique::from_name(v["technique"].as_str()?)?;
        let rationale = v["rationale"].as_str().unwrap_or("").to_string();
        let confidence = v["confidence"].as_f64().unwrap_or(0.5).clamp(0.0, 1.0);
        Some(TechniqueChoice {
            technique,
            rationale,
            confidence,
            from_llm: true,
        })
    })();
    parsed.unwrap_or_else(|| fallback_technique(signals))
}

/// Build the DAG shape for a technique: chain techniques get the
/// ordered links, others get their canonical step sequence.
pub fn dag_for_technique(
    problem: &str,
    choice: &TechniqueChoice,
    owner: &str,
    chain: Option<&FaultChain>,
) -> Result<ProblemDag, String> {
    if let Some(chain) = chain
        && matches!(
            choice.technique,
            Technique::FollowPath | Technique::HalfSplit
        )
    {
        return chain.to_dag(owner);
    }
    let steps: &[&str] = match choice.technique {
        Technique::KnownGoodSwap => &[
            "record broken behavior",
            "swap known-good part",
            "compare result",
            "swap back to confirm",
        ],
        Technique::DivideConquer => &[
            "split problem in half",
            "test each half",
            "recurse failing half",
            "verify whole",
        ],
        Technique::Differential => &[
            "list recent changes",
            "diff working vs broken",
            "bisect changes",
            "verify fix",
        ],
        Technique::FiveWhys => &[
            "state failure",
            "why 1",
            "why 2",
            "why 3",
            "root cause fix",
            "verify",
        ],
        Technique::ReproduceFirst => &[
            "capture failure",
            "minimize repro",
            "isolate cause",
            "fix",
            "verify repro gone",
        ],
        Technique::OneVariable => &[
            "baseline measurement",
            "change one variable",
            "measure",
            "keep or revert",
            "verify",
        ],
        Technique::WorkingBackwards => &[
            "define done evidence",
            "step before done",
            "step before that",
            "first action",
            "verify chain",
        ],
        _ => &[
            "simplest explanation test",
            "next simplest test",
            "fix",
            "verify",
        ],
    };
    let mut nodes = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let deps: Vec<String> = if i == 0 {
            Vec::new()
        } else {
            vec![format!("step-{}", i - 1)]
        };
        nodes.push(Node {
            id: format!("step-{i}"),
            title: step.to_string(),
            owner: owner.to_string(),
            deps,
            status: NodeStatus::Pending,
            evidence: None,
            prediction: Some(format!("{} advances {}", step, problem)),
            assignment_id: None,
            attempts: 0,
        });
    }
    ProblemDag::new(problem, nodes)
}

/// Flexible path: switch technique when evidence stalls or a node
/// fails past attempts. Reason recorded for learning.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TechniqueSwitch {
    pub from: Technique,
    pub to: Technique,
    pub reason: String,
}

pub fn switch_on_stall(
    current: &TechniqueChoice,
    failed_nodes: usize,
    stalled_cycles: usize,
) -> Option<TechniqueSwitch> {
    if failed_nodes == 0 && stalled_cycles < 3 {
        return None;
    }
    let to = match current.technique {
        Technique::FollowPath => Technique::HalfSplit,
        Technique::HalfSplit => Technique::KnownGoodSwap,
        Technique::SimplestFirst => Technique::FiveWhys,
        Technique::ReproduceFirst => Technique::Differential,
        _ => Technique::DivideConquer,
    };
    if to == current.technique {
        return None;
    }
    Some(TechniqueSwitch {
        from: current.technique,
        to,
        reason: format!(
            "stalled: {failed_nodes} failed nodes, {stalled_cycles} cycles no evidence"
        ),
    })
}

/// Outcome record feeding reliability compare (task_key = technique)
/// and the learning engine.
pub fn technique_trajectory(
    choice: &TechniqueChoice,
    dag: &ProblemDag,
    switch: Option<&TechniqueSwitch>,
) -> crate::reliability::Trajectory {
    crate::reliability::Trajectory {
        task_key: format!("technique:{}", choice.technique.name()),
        success: dag.is_solved(),
        steps: dag
            .nodes
            .iter()
            .filter(|n| n.status == NodeStatus::Done)
            .map(|n| n.title.clone())
            .collect(),
        context: switch
            .map(|s| {
                vec![format!(
                    "switched {}->{}: {}",
                    s.from.name(),
                    s.to.name(),
                    s.reason
                )]
            })
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod technique_tests {
    use super::*;

    #[test]
    fn fallback_rules_and_llm_parse() {
        let chain = ProblemSignals {
            has_ordered_chain: true,
            chain_len: 5,
            ..Default::default()
        };
        assert_eq!(fallback_technique(&chain).technique, Technique::FollowPath);
        let long = ProblemSignals {
            has_ordered_chain: true,
            chain_len: 12,
            ..Default::default()
        };
        assert_eq!(fallback_technique(&long).technique, Technique::HalfSplit);
        let flaky = ProblemSignals {
            intermittent: true,
            ..Default::default()
        };
        assert_eq!(
            fallback_technique(&flaky).technique,
            Technique::ReproduceFirst
        );
        let llm = parse_technique_choice(
            "answer: {\"technique\":\"five-whys\",\"rationale\":\"recurring\",\"confidence\":0.8}",
            &chain,
        );
        assert_eq!(llm.technique, Technique::FiveWhys);
        assert!(llm.from_llm);
        let bad = parse_technique_choice("no json here", &chain);
        assert_eq!(bad.technique, Technique::FollowPath);
        assert!(!bad.from_llm);
        assert!(technique_prompt("car no-start", &chain).contains("follow-path"));
    }

    #[test]
    fn dag_per_technique_and_switch() {
        let choice = TechniqueChoice {
            technique: Technique::FiveWhys,
            rationale: "recurring".into(),
            confidence: 0.8,
            from_llm: true,
        };
        let dag = dag_for_technique("log growth", &choice, "Sentinel", None).unwrap();
        assert_eq!(dag.ready_nodes(), vec!["step-0"]);
        assert!(switch_on_stall(&choice, 0, 1).is_none());
        let sw = switch_on_stall(&choice, 1, 3).unwrap();
        assert_eq!(sw.to, Technique::DivideConquer);
        let traj = technique_trajectory(&choice, &dag, Some(&sw));
        assert_eq!(traj.task_key, "technique:five-whys");
        assert!(!traj.success);
        assert!(traj.context[0].contains("switched"));
    }
}

/// Self-repair escalation ladder (John, Dec 23): error log /
/// restart spike always — Helix finds its own errors and fixes
/// them, or asks Rook, then John. Detect -> diagnose (technique
/// router) -> fix within allowed scope (assignment, evidence,
/// verifier) -> code change goes to self-improve proposal / PR
/// queue, never merge or restart live -> uncertain, risky, or
/// blocked escalates mess hall to Rook, then John with evidence
/// and options. Dedupe by signature, cooldown, caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorSource {
    ErrorLog,
    RestartSpike,
    Sentinel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Escalation {
    /// Within allowed scope: Rook assignment, evidence, verifier.
    FixInScope { assignment: String },
    /// Needs code: proposal/PR queue only. Never merge/restart.
    CodeProposal { queue_note: String },
    /// Uncertain/risky/blocked: Rook first, then John.
    AskRookThenJohn {
        message: String,
        options: Vec<String>,
    },
    /// Deduped or cooling down: stay quiet.
    Suppressed { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorSignal {
    pub source: ErrorSource,
    pub signature: String,
    pub evidence: String,
    pub count: usize,
    pub needs_code_change: bool,
    pub risky: bool,
    pub confidence: f64,
}

pub const ESCALATION_COOLDOWN_MS: u64 = 6 * 60 * 60 * 1000;
pub const MAX_ESCALATIONS_PER_DAY: usize = 5;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct EscalationLedger {
    pub last_seen_ms: HashMap<String, u64>,
    pub day: u64,
    pub escalations_today: usize,
}

impl EscalationLedger {
    /// Decide the ladder rung. Pure decision; caller acts on it.
    pub fn decide(
        &mut self,
        signal: &ErrorSignal,
        signals: &ProblemSignals,
        now_ms: u64,
    ) -> Escalation {
        let day = now_ms / 86_400_000;
        if day != self.day {
            self.day = day;
            self.escalations_today = 0;
        }
        if let Some(last) = self.last_seen_ms.get(&signal.signature)
            && now_ms.saturating_sub(*last) < ESCALATION_COOLDOWN_MS
        {
            return Escalation::Suppressed {
                reason: format!("signature {} in cooldown", signal.signature),
            };
        }
        if self.escalations_today >= MAX_ESCALATIONS_PER_DAY {
            return Escalation::Suppressed {
                reason: "daily escalation cap reached".into(),
            };
        }
        self.last_seen_ms.insert(signal.signature.clone(), now_ms);
        self.escalations_today += 1;

        let choice = fallback_technique(signals);
        if signal.risky || signal.confidence < 0.5 {
            return Escalation::AskRookThenJohn {
                message: format!(
                    "@Colonel Rook self-repair blocked: {} x{} evidence: {}. Technique {} but confidence {:.2} risky={}. Escalate to John if unresolved.",
                    signal.signature,
                    signal.count,
                    signal.evidence,
                    choice.technique.name(),
                    signal.confidence,
                    signal.risky
                ),
                options: vec![
                    "approve scoped fix assignment".into(),
                    "file self-improve proposal".into(),
                    "watch and wait".into(),
                ],
            };
        }
        if signal.needs_code_change {
            return Escalation::CodeProposal {
                queue_note: format!(
                    "self-improve proposal: {} x{} evidence: {} technique {} — PR queue only, never merge or restart live",
                    signal.signature,
                    signal.count,
                    signal.evidence,
                    choice.technique.name()
                ),
            };
        }
        Escalation::FixInScope {
            assignment: format!(
                "ASSIGN @Sentinel: self-repair {} x{} via {}: diagnose, fix within scope, report evidence. Evidence so far: {}",
                signal.signature,
                signal.count,
                choice.technique.name(),
                signal.evidence
            ),
        }
    }

    /// Act on a decision in the mess hall where that is the rung.
    pub fn act(&self, escalation: &Escalation) -> Result<(), String> {
        match escalation {
            Escalation::FixInScope { assignment } => {
                crate::mess_hall::post("Colonel Rook", assignment)?;
            }
            Escalation::AskRookThenJohn { message, options } => {
                let text = format!("{message} Options: {}", options.join(" / "));
                crate::mess_hall::post("Sentinel", &text)?;
            }
            Escalation::CodeProposal { .. } | Escalation::Suppressed { .. } => {}
        }
        Ok(())
    }
}

/// Restart spike detector: N restarts inside a window is a signal.
pub fn restart_spike(restart_ms: &[u64], window_ms: u64, threshold: usize) -> bool {
    restart_ms.iter().any(|start| {
        restart_ms
            .iter()
            .filter(|t| **t >= *start && **t - *start <= window_ms)
            .count()
            >= threshold
    })
}

#[cfg(test)]
mod escalation_tests {
    use super::*;

    fn signal(needs_code: bool, risky: bool, confidence: f64) -> ErrorSignal {
        ErrorSignal {
            source: ErrorSource::ErrorLog,
            signature: "log-rotation-fail".into(),
            evidence: "error log 42 lines same signature".into(),
            count: 42,
            needs_code_change: needs_code,
            risky,
            confidence,
        }
    }

    #[test]
    fn ladder_rungs_and_dedupe() {
        let signals = ProblemSignals {
            has_ordered_chain: true,
            chain_len: 4,
            ..Default::default()
        };
        let mut ledger = EscalationLedger::default();
        match ledger.decide(&signal(false, false, 0.9), &signals, 1_000_000) {
            Escalation::FixInScope { assignment } => {
                assert!(assignment.contains("ASSIGN @Sentinel"))
            }
            other => panic!("expected fix in scope, got {other:?}"),
        }
        // Same signature inside cooldown: suppressed.
        match ledger.decide(&signal(false, false, 0.9), &signals, 2_000_000) {
            Escalation::Suppressed { .. } => {}
            other => panic!("expected suppressed, got {other:?}"),
        }
        let mut ledger2 = EscalationLedger::default();
        match ledger2.decide(&signal(true, false, 0.9), &signals, 1_000_000) {
            Escalation::CodeProposal { queue_note } => assert!(queue_note.contains("never merge")),
            other => panic!("expected code proposal, got {other:?}"),
        }
        let mut ledger3 = EscalationLedger::default();
        match ledger3.decide(&signal(false, true, 0.3), &signals, 1_000_000) {
            Escalation::AskRookThenJohn { options, .. } => assert_eq!(options.len(), 3),
            other => panic!("expected ask rook, got {other:?}"),
        }
        assert!(restart_spike(&[0, 60_000, 120_000], 300_000, 3));
        assert!(!restart_spike(&[0, 3_600_000], 300_000, 3));
    }
}
