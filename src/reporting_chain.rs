//! Deterministic crew reporting chain (task 511).
//!
//! John, 2027-01-01: he asked Radar for a check-register security and
//! balance report and got nothing, because nobody had told the crew the
//! chain exists. Rosey owns the register, Sentinel owns security watch,
//! Trace owns the Gmail watch, Radar collects and synthesizes, John is
//! the final reader. Personas were generic ("report verdict first"),
//! the mess hall said no task reports, and the only wired line was
//! Radar -> Rook scuttlebutt. REPORT closure was in-memory only.
//!
//! This module is the chain as code, not prompt hope:
//! - `CHAIN` names each source, its topic, and its local-only /
//!   report-only flags. Dispatch pins local-only from it, so a finance
//!   or mail report can never ride a cloud backend.
//! - `prompt_block_for_role` is injected at dispatch composition, so a
//!   source knows it reports to Radar and Radar knows it collects for
//!   John even when the live persona file predates the chain (the
//!   `.pending` migration covers the files themselves).
//! - The report ledger is an append-only JSONL under
//!   `<runtime>/reports/report_ledger.jsonl`. A report only files with
//!   evidence (digit or checked/found/result/clean/error/cannot, never
//!   promise-only); Radar's collect folds filed -> collected ->
//!   delivered events, so a restart cannot lose a filed report or
//!   resurrect a delivered one. Posting is not doing: closure needs
//!   the evidence line in the ledger.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The collector every chain source reports to.
pub const COLLECTOR_ROLE: &str = "corporal-radar";
pub const COLLECTOR_NAME: &str = "Corporal Radar";
/// Final reader of every synthesized report.
pub const FINAL_READER: &str = "John";

/// One deterministic reporting line: source -> Radar -> John.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainLink {
    pub source_role: &'static str,
    pub source_name: &'static str,
    /// What this source reports on.
    pub topic: &'static str,
    /// Topic keywords that route a collect request to this link.
    pub keywords: &'static [&'static str],
    /// Never cloud: dispatch pins local backends for this source and
    /// for any Radar collect that includes its reports.
    pub local_only: bool,
    /// Source observes and reports only; it never mutates its domain
    /// (Trace: no mail delete/archive/label/send, ever).
    pub report_only: bool,
}

pub const CHAIN: &[ChainLink] = &[
    ChainLink {
        source_role: "base-accounting",
        source_name: "Sergeant Rosey",
        topic: "check-register balance and security: register totals, reconciliation, duplicates/gaps, cabinet hash state",
        keywords: &[
            "check register",
            "checking register",
            "bank register",
            "register",
            "balance",
            "accounting",
            "receipts",
            "finance",
        ],
        local_only: true,
        report_only: false,
    },
    ChainLink {
        source_role: "sentinel",
        source_name: "Sentinel",
        topic: "security watch: risks, anomalies, network/canary state, anything that could bite",
        keywords: &[
            "security",
            "sentinel",
            "canary",
            "network watch",
            "anomaly",
            "anomalies",
            "risk",
        ],
        local_only: true,
        report_only: false,
    },
    ChainLink {
        source_role: "gmail-monitor",
        source_name: "Sergeant Trace",
        topic: "Gmail spam/inbox watch: sender, subject, date, counts, why it looks like spam",
        keywords: &["gmail", "spam", "inbox", "mail", "email"],
        local_only: true,
        report_only: true,
    },
];

/// Chain link owning a role (aliases/display names resolve first).
pub fn link_for_role(role: &str) -> Option<&'static ChainLink> {
    let stem = crate::persona::resolve_role_stem(role)?;
    CHAIN.iter().find(|l| l.source_role == stem)
}

pub fn is_collector(role: &str) -> bool {
    crate::persona::resolve_role_stem(role).as_deref() == Some(COLLECTOR_ROLE)
}

/// True when dispatch must pin local-only for this role: a chain
/// source with the flag, or Radar collecting (his synthesis may carry
/// finance/mail contents, so the collect run itself stays local).
pub fn role_local_only(role: &str) -> bool {
    link_for_role(role).is_some_and(|l| l.local_only) || is_collector(role)
}

/// Links a collect request touches, by topic keywords. Empty = all.
pub fn links_for_request(request: &str) -> Vec<&'static ChainLink> {
    let t = request.to_lowercase();
    let hits: Vec<&ChainLink> = CHAIN
        .iter()
        .filter(|l| l.keywords.iter().any(|k| t.contains(k)))
        .collect();
    if hits.is_empty() {
        CHAIN.iter().collect()
    } else {
        hits
    }
}

/// Dispatch-injected chain orders for a role, or None off-chain.
/// Injected at composition so live persona files that predate the
/// chain still dispatch knowing it; shipped seeds carry the same
/// text for John's reading.
pub fn prompt_block_for_role(role: &str) -> Option<String> {
    if let Some(link) = link_for_role(role) {
        let mut s = format!(
            "## Reporting chain (standing orders)\nYou report to {COLLECTOR_NAME} on: {}. \
             When asked for a report (by John, the commander, or Radar's collect), do the \
             work with your tools THIS turn, then file it with the report_file tool \
             (from=\"{}\", topic, summary verdict-first, evidence = the numbers/counts/\
             hashes you actually read). A report without evidence is rejected by the \
             ledger. Radar synthesizes filed reports for {FINAL_READER}; filing is how \
             your report reaches him — a mess-hall post is not a report, and account \
             numbers, balances, register contents, and mail contents never go in the \
             mess hall.",
            link.topic, link.source_name
        );
        if link.local_only {
            s.push_str(
                " This chain is local-only: never send its contents to Gemini or any \
                 cloud backend; if no local backend is up, fail loudly.",
            );
        }
        if link.report_only {
            s.push_str(
                " You are report-only on this chain: never delete, trash, archive, \
                 label, move, mark, unsubscribe, or send mail — observe, count, file.",
            );
        }
        return Some(s);
    }
    if is_collector(role) {
        let sources: Vec<String> = CHAIN
            .iter()
            .map(|l| format!("{} ({})", l.source_name, l.topic))
            .collect();
        return Some(format!(
            "## Reporting chain (standing orders)\nYou are the collector: {} report to you, \
             and you synthesize their filed reports for {FINAL_READER}. When {FINAL_READER} \
             asks you for a report, FIRST call report_collect (topic = what he asked about) \
             and synthesize only what the ledger shows, verdict first, evidence cited per \
             source. If a source has filed nothing on the topic, say that source has not \
             reported yet — never invent its numbers; the commander dispatches the source \
             to file, then you collect again. After {FINAL_READER} has the synthesis, mark \
             it delivered with report_collect delivered_ids. Chain contents are local-only \
             (finance/mail/security): never route them to a cloud backend.",
            sources.join("; ")
        ));
    }
    None
}

/// Evidence bar shared by ledger filing and mess-hall REPORT closure:
/// a digit or a past-tense result word, never promise-only. "done"
/// alone is not evidence.
pub fn has_evidence(text: &str) -> bool {
    if crate::mess_hall::is_promise_only(text) {
        return false;
    }
    text.chars().any(|c| c.is_ascii_digit())
        || [
            "found",
            "checked",
            "result",
            "healthy",
            "clean",
            "error",
            "cannot",
            "can't",
            "unable",
            "reconciled",
            "verified",
        ]
        .iter()
        .any(|w| text.to_lowercase().contains(w))
}

// ── Persistent report ledger ─────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LedgerEventKind {
    Filed,
    Collected,
    Delivered,
    AssignmentOpened,
    AssignmentClosed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEvent {
    pub id: u64,
    pub at_ms: u64,
    pub kind: LedgerEventKind,
    pub source_role: String,
    pub source_name: String,
    pub topic: String,
    pub local_only: bool,
    pub report_only: bool,
    pub summary: String,
    pub evidence: String,
}

/// A filed report folded with its collect/deliver state.
#[derive(Debug, Clone, Serialize)]
pub struct FiledReport {
    pub id: u64,
    pub at_ms: u64,
    pub source_role: String,
    pub source_name: String,
    pub topic: String,
    pub local_only: bool,
    pub report_only: bool,
    pub summary: String,
    pub evidence: String,
    pub collected: bool,
    pub delivered: bool,
}

pub fn ledger_path_in(dir: &Path) -> PathBuf {
    dir.join("reports").join("report_ledger.jsonl")
}

fn read_events(path: &Path) -> Vec<LedgerEvent> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn append_event(path: &Path, event: &LedgerEvent) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| e.to_string())?;
    let line = serde_json::to_string(event).map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| e.to_string())?;
    f.sync_data().map_err(|e| e.to_string())
}

fn next_id(events: &[LedgerEvent]) -> u64 {
    events.iter().map(|e| e.id).max().unwrap_or(0) + 1
}

/// File one chain report. Only chain sources file; evidence is
/// required; topic defaults to the link topic. Returns the ledger id.
pub fn file_report_in(
    dir: &Path,
    from: &str,
    topic: &str,
    summary: &str,
    evidence: &str,
) -> Result<u64, String> {
    let link = link_for_role(from).ok_or_else(|| {
        format!(
            "report_file: {from} is not a reporting-chain source ({}); \
             chain reports file from the source, Radar collects",
            CHAIN
                .iter()
                .map(|l| l.source_name)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let summary = summary.trim();
    let evidence = evidence.trim();
    if summary.is_empty() {
        return Err("report_file needs a non-empty summary (verdict first)".into());
    }
    if !has_evidence(evidence) {
        return Err(
            "report_file rejected: evidence must carry numbers or a checked/found/result \
             line you actually read — a promise or a bare done is not a report"
                .into(),
        );
    }
    let path = ledger_path_in(dir);
    let events = read_events(&path);
    let id = next_id(&events);
    append_event(
        &path,
        &LedgerEvent {
            id,
            at_ms: crate::utils::now_ms(),
            kind: LedgerEventKind::Filed,
            source_role: link.source_role.to_string(),
            source_name: link.source_name.to_string(),
            topic: if topic.trim().is_empty() {
                link.topic.to_string()
            } else {
                topic.trim().chars().take(200).collect()
            },
            local_only: link.local_only,
            report_only: link.report_only,
            summary: summary.chars().take(2000).collect(),
            evidence: evidence.chars().take(2000).collect(),
        },
    )?;
    Ok(id)
}

/// Fold the ledger into filed reports with collect/deliver state.
pub fn filed_reports_in(dir: &Path) -> Vec<FiledReport> {
    let events = read_events(&ledger_path_in(dir));
    let mut out: Vec<FiledReport> = Vec::new();
    for e in &events {
        match e.kind {
            LedgerEventKind::Filed => out.push(FiledReport {
                id: e.id,
                at_ms: e.at_ms,
                source_role: e.source_role.clone(),
                source_name: e.source_name.clone(),
                topic: e.topic.clone(),
                local_only: e.local_only,
                report_only: e.report_only,
                summary: e.summary.clone(),
                evidence: e.evidence.clone(),
                collected: false,
                delivered: false,
            }),
            LedgerEventKind::Collected => {
                if let Some(r) = out.iter_mut().find(|r| r.id == e.id) {
                    r.collected = true;
                }
            }
            LedgerEventKind::Delivered => {
                if let Some(r) = out.iter_mut().find(|r| r.id == e.id) {
                    r.collected = true;
                    r.delivered = true;
                }
            }
            LedgerEventKind::AssignmentOpened | LedgerEventKind::AssignmentClosed => {}
        }
    }
    out
}

fn mark_in(dir: &Path, ids: &[u64], kind: LedgerEventKind) -> Result<Vec<u64>, String> {
    let path = ledger_path_in(dir);
    let reports = filed_reports_in(dir);
    let mut marked = Vec::new();
    for id in ids {
        let Some(r) = reports.iter().find(|r| r.id == *id) else {
            continue;
        };
        let already = match kind {
            LedgerEventKind::Collected => r.collected,
            LedgerEventKind::Delivered => r.delivered,
            _ => true,
        };
        if already {
            continue;
        }
        append_event(
            &path,
            &LedgerEvent {
                id: *id,
                at_ms: crate::utils::now_ms(),
                kind: kind.clone(),
                source_role: r.source_role.clone(),
                source_name: r.source_name.clone(),
                topic: r.topic.clone(),
                local_only: r.local_only,
                report_only: r.report_only,
                summary: String::new(),
                evidence: String::new(),
            },
        )?;
        marked.push(*id);
    }
    Ok(marked)
}

/// Radar's collect entry point: undelivered reports for the requested
/// topic links, grouped per source, marking them collected. Sources
/// with nothing filed are named as missing — never synthesized.
pub fn collect_in(dir: &Path, request: &str) -> Result<String, String> {
    let links = links_for_request(request);
    let reports: Vec<FiledReport> = filed_reports_in(dir)
        .into_iter()
        .filter(|r| !r.delivered && links.iter().any(|l| l.source_role == r.source_role))
        .collect();
    let ids: Vec<u64> = reports.iter().map(|r| r.id).collect();
    mark_in(dir, &ids, LedgerEventKind::Collected)?;
    let mut out =
        format!("Reporting chain collect for {FINAL_READER} (collector {COLLECTOR_NAME}):\n");
    for link in &links {
        let mine: Vec<&FiledReport> = reports
            .iter()
            .filter(|r| r.source_role == link.source_role)
            .collect();
        if mine.is_empty() {
            out.push_str(&format!(
                "- {}: NO REPORT FILED on {} — say so plainly; commander dispatches {} to file, then collect again.\n",
                link.source_name, link.topic, link.source_name
            ));
        } else {
            for r in mine {
                out.push_str(&format!(
                    "- #{} {} [{}]{}: {}\n  evidence: {}\n",
                    r.id,
                    r.source_name,
                    r.topic,
                    if r.local_only { " (local-only)" } else { "" },
                    r.summary,
                    r.evidence
                ));
            }
        }
    }
    out.push_str(&format!(
        "Synthesize verdict-first for {FINAL_READER}, cite evidence per source, then mark delivered: report_collect with delivered_ids [{}].",
        ids.iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    Ok(out)
}

/// Persist a mess-hall assignment open/close so REPORT closure state
/// survives restart (best-effort: the room keeps working if the disk
/// write fails, the ledger just misses that event).
pub fn record_assignment_event(id: u64, owner: &str, task: &str, closed: bool, evidence: &str) {
    if !crate::persona::persona_dir_is_set() {
        return;
    }
    let dir = crate::persona::persona_dir();
    let _ = append_event(
        &ledger_path_in(&dir),
        &LedgerEvent {
            id,
            at_ms: crate::utils::now_ms(),
            kind: if closed {
                LedgerEventKind::AssignmentClosed
            } else {
                LedgerEventKind::AssignmentOpened
            },
            source_role: crate::persona::resolve_role_stem(owner).unwrap_or_default(),
            source_name: owner.to_string(),
            topic: task.chars().take(200).collect(),
            local_only: false,
            report_only: false,
            summary: String::new(),
            evidence: evidence.chars().take(2000).collect(),
        },
    );
}

// ── Tools ────────────────────────────────────────────────────────────

pub fn tool_file(args: &serde_json::Value) -> String {
    match file_report_in(
        &crate::persona::persona_dir(),
        args["from"].as_str().unwrap_or(""),
        args["topic"].as_str().unwrap_or(""),
        args["summary"].as_str().unwrap_or(""),
        args["evidence"].as_str().unwrap_or(""),
    ) {
        Ok(id) => format!(
            "report #{id} filed in the ledger for {COLLECTOR_NAME} to collect for {FINAL_READER}"
        ),
        Err(e) => format!("error: {e}"),
    }
}

pub fn tool_collect(args: &serde_json::Value) -> String {
    let dir = crate::persona::persona_dir();
    if let Some(ids) = args["delivered_ids"].as_array() {
        let ids: Vec<u64> = ids.iter().filter_map(|v| v.as_u64()).collect();
        if !ids.is_empty() {
            return match mark_in(&dir, &ids, LedgerEventKind::Delivered) {
                Ok(marked) => format!("marked delivered to {FINAL_READER}: {marked:?}"),
                Err(e) => format!("error: {e}"),
            };
        }
    }
    match collect_in(&dir, args["topic"].as_str().unwrap_or("")) {
        Ok(s) => s,
        Err(e) => format!("error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helix-reporting-chain-{tag}-{}",
            crate::utils::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn chain_links_flags_and_routing() {
        assert_eq!(CHAIN.len(), 3);
        let rosey = link_for_role("Rosey").unwrap();
        assert_eq!(rosey.source_role, "base-accounting");
        assert!(rosey.local_only && !rosey.report_only);
        let trace = link_for_role("Sergeant Trace").unwrap();
        assert!(trace.local_only && trace.report_only);
        assert!(link_for_role("Sentinel").is_some());
        assert!(link_for_role("Corporal Vera").is_none());
        assert!(is_collector("Radar"));
        assert!(role_local_only("base-accounting"));
        assert!(role_local_only("corporal-radar"));
        assert!(!role_local_only("chat-task-read"));
        // Topic routing: register -> Rosey (+Sentinel security word),
        // spam -> Trace, unknown -> whole chain.
        let reg = links_for_request("security and balance on the check register");
        assert!(reg.iter().any(|l| l.source_role == "base-accounting"));
        assert!(reg.iter().any(|l| l.source_role == "sentinel"));
        let spam = links_for_request("spam check");
        assert_eq!(spam.len(), 1);
        assert_eq!(spam[0].source_role, "gmail-monitor");
        assert_eq!(links_for_request("weekly report").len(), 3);
    }

    #[test]
    fn prompt_blocks_name_the_chain() {
        let rosey = prompt_block_for_role("base-accounting").unwrap();
        assert!(rosey.contains("report to Corporal Radar"));
        assert!(rosey.contains("report_file"));
        assert!(rosey.contains("local-only"));
        let trace = prompt_block_for_role("gmail-monitor").unwrap();
        assert!(trace.contains("report-only"));
        let radar = prompt_block_for_role("corporal-radar").unwrap();
        assert!(radar.contains("report_collect"));
        assert!(radar.contains("Sergeant Rosey"));
        assert!(radar.contains("never invent"));
        assert!(prompt_block_for_role("chat-task-read").is_none());
    }

    #[test]
    fn ledger_files_collects_delivers_and_requires_evidence() {
        let dir = temp_dir("ledger");
        // Evidence bar: bare done / promise rejected, non-source rejected.
        assert!(file_report_in(&dir, "Sergeant Rosey", "", "done", "done").is_err());
        assert!(
            file_report_in(&dir, "Sergeant Rosey", "", "will check", "I will check it").is_err()
        );
        assert!(file_report_in(&dir, "Corporal Vera", "", "x", "found 3").is_err());
        let id = file_report_in(
            &dir,
            "Sergeant Rosey",
            "check register",
            "register reconciles, no duplicates",
            "checked 412 rows, balance reconciled, 0 gaps",
        )
        .unwrap();
        // Collect names Rosey's report and the missing sources.
        let bundle = collect_in(&dir, "security and balance on the check register").unwrap();
        assert!(bundle.contains("412 rows"), "{bundle}");
        assert!(bundle.contains("NO REPORT FILED"), "{bundle}");
        let reports = filed_reports_in(&dir);
        assert_eq!(reports.len(), 1);
        assert!(reports[0].collected && !reports[0].delivered);
        // Delivered folds persistently; second collect is empty of it.
        mark_in(&dir, &[id], LedgerEventKind::Delivered).unwrap();
        let reports = filed_reports_in(&dir);
        assert!(reports[0].delivered);
        let bundle = collect_in(&dir, "check register").unwrap();
        assert!(!bundle.contains("412 rows"), "{bundle}");
        // Ledger file is append-only JSONL under reports/.
        assert!(ledger_path_in(&dir).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
