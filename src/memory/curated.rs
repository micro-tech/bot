//! Slow/fast curated memory (FWEM-inspired, inspectable).
//!
//! Adapted from the fast-weight external memory idea (Dec 2026 video,
//! parts I/II) without literal weight-space storage: memory stays
//! plain JSON John can read, diff, and delete.
//!
//! - **Slow layer**: stable identity, standing instructions, durable
//!   lessons. No expiry. Entries only arrive by explicit promotion
//!   from fast (`memory_promote`), never by a casual write.
//! - **Fast layer**: episodic facts/decisions with a TTL (default
//!   30 days). Expired entries stop surfacing on read.
//! - **Cue -> implication entries** (the W1/W2 split, in text): the
//!   cue is the trigger/context that should retrieve the entry, the
//!   implication is the fact/lesson/action it contributes.
//! - **Curator writer**: every write is state-aware. Before storing,
//!   the curator checks current memory: an exact cue+implication is
//!   a duplicate (no write), the same cue with a new implication
//!   supersedes the old entry (history kept, marked), and similar
//!   cues are reported back as related so contradictions surface
//!   instead of silently piling up.
//!
//! Storage: one JSON file (`HELIX_CURATED_MEMORY_FILE`, default
//! `curated_memory.json` beside beliefs.json), rewritten atomically
//! (tmp + rename) per mutation. Low-frequency writes only.

use super::policy::{
    AnswerMode, ConflictMode, MemoryPolicy, RetrievalMode, TopicMode, WritingMode,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const DEFAULT_FILE: &str = "curated_memory.json";
pub const DEFAULT_FAST_TTL_DAYS: u64 = 30;
const DAY_MS: u64 = 86_400_000;
const MAX_CUE: usize = 300;
const MAX_IMPLICATION: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    Slow,
    Fast,
}

impl Layer {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "slow" => Some(Self::Slow),
            "fast" => Some(Self::Fast),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Slow => "slow",
            Self::Fast => "fast",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub layer: Layer,
    /// Trigger/context that should retrieve this entry.
    pub cue: String,
    /// Fact, lesson, or action the cue contributes.
    pub implication: String,
    pub author: String,
    pub at_ms: u64,
    /// Fast-layer expiry; `None` = never (always for slow).
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
    /// Id of the entry this one replaced, if any.
    #[serde(default)]
    pub supersedes: Option<u64>,
    /// Id of the entry that replaced this one; set = history only.
    #[serde(default)]
    pub superseded_by: Option<u64>,
    /// Conflict scope (MemDirector validity): a newer fact only
    /// invalidates an older one inside the same scope. Empty =
    /// global. Old store files default to global.
    #[serde(default)]
    pub scope: String,
    /// Topic link for expansion (explicit, or derived from cue).
    #[serde(default)]
    pub topic: String,
    /// First-class validity: false once superseded/invalidated,
    /// even if the entry is kept as history.
    #[serde(default = "default_valid")]
    pub valid: bool,
}

fn default_valid() -> bool {
    true
}

impl Entry {
    fn live(&self, now_ms: u64) -> bool {
        self.valid
            && self.superseded_by.is_none()
            && self.expires_at_ms.map(|e| e > now_ms).unwrap_or(true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CuratorAction {
    Inserted,
    Duplicate,
    Superseded(u64),
    /// Policy writing=no_write: router said this is not memory.
    Skipped,
}

#[derive(Debug, Clone)]
pub struct WriteOutcome {
    pub action: CuratorAction,
    pub entry_id: u64,
    /// Live entries with similar cues the writer should know about.
    pub related: Vec<Entry>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    next_id: u64,
    entries: Vec<Entry>,
}

pub struct CuratedMemory {
    path: PathBuf,
    store: Store,
}

fn default_path() -> PathBuf {
    PathBuf::from(
        std::env::var("HELIX_CURATED_MEMORY_FILE").unwrap_or_else(|_| DEFAULT_FILE.into()),
    )
}

fn normalize(s: &str) -> String {
    s.to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn tokens(s: &str) -> HashSet<String> {
    normalize(s)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Jaccard similarity of cue token sets, 0.0..=1.0.
fn cue_similarity(a: &str, b: &str) -> f64 {
    let (ta, tb) = (tokens(a), tokens(b));
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count() as f64;
    let union = ta.union(&tb).count() as f64;
    inter / union
}

impl CuratedMemory {
    pub fn load_from(path: &Path) -> Self {
        let store = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Self {
            path: path.to_path_buf(),
            store,
        }
    }

    pub fn load() -> Self {
        Self::load_from(&default_path())
    }

    fn save(&self) -> Result<(), String> {
        let tmp = self.path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&self.store)
            .map_err(|e| format!("serialize curated memory: {e}"))?;
        std::fs::write(&tmp, text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| format!("rename {}: {e}", self.path.display()))
    }

    /// State-aware curator write into the fast layer, default
    /// policy. Slow entries are promotion-only (see `promote`).
    pub fn write_fast(
        &mut self,
        cue: &str,
        implication: &str,
        author: &str,
        ttl_days: Option<u64>,
        now_ms: u64,
    ) -> Result<WriteOutcome, String> {
        self.write_fast_with(
            cue,
            implication,
            author,
            ttl_days,
            now_ms,
            "",
            "",
            MemoryPolicy::route(cue),
        )
    }

    /// Policy-driven write (MemDirector six-tuple): writing mode
    /// shapes what is stored, conflict mode + scope decide what a
    /// new fact invalidates, topic mode links the entry for
    /// expansion. Validity is explicit: invalidated entries stay
    /// as history with `valid=false` and a replacement link.
    #[allow(clippy::too_many_arguments)]
    pub fn write_fast_with(
        &mut self,
        cue: &str,
        implication: &str,
        author: &str,
        ttl_days: Option<u64>,
        now_ms: u64,
        scope: &str,
        topic: &str,
        policy: MemoryPolicy,
    ) -> Result<WriteOutcome, String> {
        if policy.writing == WritingMode::NoWrite {
            return Ok(WriteOutcome {
                action: CuratorAction::Skipped,
                entry_id: 0,
                related: Vec::new(),
            });
        }
        let cue: String = cue.trim().chars().take(MAX_CUE).collect();
        let mut implication: String = implication.trim().chars().take(MAX_IMPLICATION).collect();
        if policy.writing == WritingMode::SummaryOnly {
            // First sentence, capped: raw dumps do not become memory.
            if let Some(end) = implication.find(". ") {
                implication.truncate(end + 1);
            }
            implication = implication.chars().take(240).collect();
        }
        if cue.is_empty() || implication.is_empty() {
            return Err("memory_write needs non-empty cue and implication".into());
        }
        let author = if author.trim().is_empty() {
            "unknown"
        } else {
            author.trim()
        };
        let scope = normalize(scope);
        let topic = match policy.topic {
            TopicMode::None => String::new(),
            TopicMode::Explicit => normalize(topic),
            TopicMode::CueTopic => {
                let given = normalize(topic);
                if given.is_empty() {
                    normalize(&cue)
                        .split_whitespace()
                        .take(3)
                        .collect::<Vec<_>>()
                        .join("-")
                } else {
                    given
                }
            }
        };

        let related: Vec<Entry> = self
            .store
            .entries
            .iter()
            .filter(|e| e.live(now_ms) && cue_similarity(&e.cue, &cue) >= 0.5)
            .cloned()
            .collect();

        // Exact duplicate inside the same scope: no write.
        if let Some(dup) = related.iter().find(|e| {
            e.scope == scope
                && normalize(&e.cue) == normalize(&cue)
                && normalize(&e.implication) == normalize(&implication)
        }) {
            return Ok(WriteOutcome {
                action: CuratorAction::Duplicate,
                entry_id: dup.id,
                related,
            });
        }

        // Conflict: same cue, same scope, new implication. A fact
        // in a different scope never invalidates this one.
        let conflicting: Vec<u64> = related
            .iter()
            .filter(|e| e.scope == scope && normalize(&e.cue) == normalize(&cue))
            .map(|e| e.id)
            .collect();
        let invalidate: Vec<u64> = match policy.conflict {
            ConflictMode::KeepBoth => Vec::new(),
            ConflictMode::ReplaceOne => conflicting.into_iter().take(1).collect(),
            ConflictMode::ReplaceMany | ConflictMode::PreferLatest => conflicting,
        };
        let supersedes = invalidate.first().copied();

        let id = self.store.next_id.max(1);
        self.store.next_id = id + 1;
        let ttl = ttl_days.unwrap_or(DEFAULT_FAST_TTL_DAYS);
        self.store.entries.push(Entry {
            id,
            layer: Layer::Fast,
            cue,
            implication,
            author: author.chars().take(80).collect(),
            at_ms: now_ms,
            expires_at_ms: if ttl == 0 {
                None
            } else {
                Some(now_ms + ttl * DAY_MS)
            },
            supersedes,
            superseded_by: None,
            scope,
            topic,
            valid: true,
        });
        for old_id in &invalidate {
            if let Some(old) = self.store.entries.iter_mut().find(|e| e.id == *old_id) {
                old.superseded_by = Some(id);
                old.valid = false;
            }
        }
        self.save()?;
        Ok(WriteOutcome {
            action: supersedes
                .map(CuratorAction::Superseded)
                .unwrap_or(CuratorAction::Inserted),
            entry_id: id,
            related,
        })
    }

    /// Promote a live fast entry into the slow layer: a new slow
    /// entry carrying the same cue/implication, no expiry. The fast
    /// original is superseded so reads surface one copy.
    /// Entries invalidated by MemDirector conflicts (reasoning signal).
    pub fn invalidated_count(&self) -> usize {
        self.store.entries.iter().filter(|e| !e.valid).count()
    }

    pub fn promote(&mut self, id: u64, author: &str, now_ms: u64) -> Result<WriteOutcome, String> {
        let src = self
            .store
            .entries
            .iter()
            .find(|e| e.id == id)
            .cloned()
            .ok_or_else(|| format!("no curated memory entry #{id}"))?;
        if src.layer == Layer::Slow {
            return Err(format!("entry #{id} is already in the slow layer"));
        }
        if !src.live(now_ms) {
            return Err(format!(
                "entry #{id} is expired or superseded; write it fresh first"
            ));
        }
        let new_id = self.store.next_id.max(1);
        self.store.next_id = new_id + 1;
        self.store.entries.push(Entry {
            id: new_id,
            layer: Layer::Slow,
            cue: src.cue.clone(),
            implication: src.implication.clone(),
            author: if author.trim().is_empty() {
                src.author.clone()
            } else {
                author.trim().chars().take(80).collect()
            },
            at_ms: now_ms,
            expires_at_ms: None,
            supersedes: Some(id),
            superseded_by: None,
            scope: src.scope.clone(),
            topic: src.topic.clone(),
            valid: true,
        });
        if let Some(old) = self.store.entries.iter_mut().find(|e| e.id == id) {
            old.superseded_by = Some(new_id);
            old.valid = false;
        }
        self.save()?;
        Ok(WriteOutcome {
            action: CuratorAction::Superseded(id),
            entry_id: new_id,
            related: vec![src],
        })
    }

    /// Live entries matching `query`, best first, default policy.
    pub fn read(&self, query: &str, layer: Option<Layer>, limit: usize, now_ms: u64) -> Vec<Entry> {
        self.read_with(
            query,
            layer,
            limit,
            now_ms,
            "",
            "",
            MemoryPolicy::route(query),
        )
    }

    /// Hybrid retrieval (MemDirector): BM25-style lexical evidence
    /// over cue+implication+topic fused with structured evidence
    /// (cue similarity, topic/scope match, slow-layer standing),
    /// blended by the policy fusion weights. Only valid, unexpired
    /// entries surface; exact-label answering requires an exact cue.
    #[allow(clippy::too_many_arguments)]
    pub fn read_with(
        &self,
        query: &str,
        layer: Option<Layer>,
        limit: usize,
        now_ms: u64,
        scope: &str,
        topic: &str,
        policy: MemoryPolicy,
    ) -> Vec<Entry> {
        let scope = normalize(scope);
        let topic = normalize(topic);
        let live: Vec<&Entry> = self
            .store
            .entries
            .iter()
            .filter(|e| e.live(now_ms))
            .filter(|e| layer.map(|l| e.layer == l).unwrap_or(true))
            .filter(|e| scope.is_empty() || e.scope == scope || e.scope.is_empty())
            .filter(|e| topic.is_empty() || e.topic == topic)
            .collect();
        let q_tokens: Vec<String> = normalize(query)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        // Document frequency over live entries for BM25 idf.
        let mut df: HashMap<String, usize> = HashMap::new();
        let docs: Vec<Vec<String>> = live
            .iter()
            .map(|e| {
                normalize(&format!("{} {} {}", e.cue, e.implication, e.topic))
                    .split_whitespace()
                    .map(str::to_string)
                    .collect()
            })
            .collect();
        for doc in &docs {
            for tok in doc.iter().collect::<HashSet<_>>() {
                *df.entry(tok.clone()).or_default() += 1;
            }
        }
        let n = live.len().max(1) as f64;
        let avg_len = if docs.is_empty() {
            1.0
        } else {
            docs.iter().map(|d| d.len()).sum::<usize>() as f64 / docs.len() as f64
        }
        .max(1.0);
        let (w_lex, w_struct, w_recent) = policy.fusion.weights();

        let mut scored: Vec<(f64, &Entry)> = live
            .iter()
            .zip(docs.iter())
            .map(|(e, doc)| {
                if q_tokens.is_empty() {
                    return (0.0, *e);
                }
                // BM25 (k1=1.2, b=0.75), normalised to roughly 0..=1.
                let mut lex = 0.0;
                for qt in &q_tokens {
                    let tf = doc.iter().filter(|d| *d == qt).count() as f64;
                    if tf == 0.0 {
                        continue;
                    }
                    let idf = ((n - *df.get(qt).unwrap_or(&0) as f64 + 0.5)
                        / (*df.get(qt).unwrap_or(&0) as f64 + 0.5)
                        + 1.0)
                        .ln()
                        .max(0.0);
                    lex +=
                        idf * (tf * 2.2) / (tf + 1.2 * (0.25 + 0.75 * doc.len() as f64 / avg_len));
                }
                let lex = (lex / q_tokens.len() as f64).min(1.5) / 1.5;
                let mut structured = cue_similarity(&e.cue, query);
                // Bonuses only amplify a real match; alone they must
                // never make an unrelated entry surface.
                if structured > 0.0 || lex > 0.0 {
                    if !topic.is_empty() && e.topic == topic {
                        structured += 0.5;
                    }
                    if !scope.is_empty() && e.scope == scope {
                        structured += 0.25;
                    }
                    if e.layer == Layer::Slow {
                        structured += 0.15;
                    }
                }
                // Topic expansion: query hitting the topic surfaces it.
                if !e.topic.is_empty()
                    && q_tokens.iter().any(|q| e.topic.split('-').any(|s| s == q))
                {
                    structured += 0.3;
                }
                let age_days = now_ms.saturating_sub(e.at_ms) as f64 / DAY_MS as f64;
                let recency = 1.0 / (1.0 + age_days / 30.0);
                let score = match policy.retrieval {
                    RetrievalMode::Lexical => lex,
                    RetrievalMode::Structured => structured,
                    RetrievalMode::Hybrid => {
                        w_lex * lex
                            + w_struct * structured
                            + w_recent * recency * structured.max(lex)
                    }
                };
                (score, *e)
            })
            .filter(|(s, e)| {
                if q_tokens.is_empty() {
                    return true;
                }
                if policy.answering == AnswerMode::ExactLabel {
                    return normalize(&e.cue) == normalize(query.trim_matches('"'));
                }
                *s > 0.0
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| match (a.1.layer, b.1.layer) {
                    (Layer::Slow, Layer::Fast) => std::cmp::Ordering::Less,
                    (Layer::Fast, Layer::Slow) => std::cmp::Ordering::Greater,
                    _ => b.1.at_ms.cmp(&a.1.at_ms),
                })
        });
        scored
            .into_iter()
            .take(limit.max(1))
            .map(|(_, e)| e.clone())
            .collect()
    }
}

fn fmt_entry(e: &Entry) -> String {
    let mut s = format!(
        "#{} [{}] cue: {} => {} (by {})",
        e.id,
        e.layer.name(),
        e.cue,
        e.implication,
        e.author
    );
    if !e.scope.is_empty() {
        s.push_str(&format!(" scope={}", e.scope));
    }
    if !e.topic.is_empty() {
        s.push_str(&format!(" topic={}", e.topic));
    }
    if !e.valid {
        s.push_str(" [invalidated]");
    }
    s
}

pub fn tool_write(args: &serde_json::Value) -> String {
    let mut mem = CuratedMemory::load();
    let cue = args["cue"].as_str().unwrap_or("");
    let policy = MemoryPolicy::from_args(args, cue);
    match mem.write_fast_with(
        cue,
        args["implication"].as_str().unwrap_or(""),
        args["author"].as_str().unwrap_or(""),
        args["ttl_days"].as_u64(),
        crate::utils::now_ms(),
        args["scope"].as_str().unwrap_or(""),
        args["topic"].as_str().unwrap_or(""),
        policy,
    ) {
        Ok(out) => {
            let head = match out.action {
                CuratorAction::Inserted => format!("stored fast memory #{}", out.entry_id),
                CuratorAction::Duplicate => {
                    format!("duplicate of #{}; nothing written", out.entry_id)
                }
                CuratorAction::Superseded(old) => format!(
                    "stored fast memory #{}; supersedes #{} (invalidated)",
                    out.entry_id, old
                ),
                CuratorAction::Skipped => "policy writing=no_write; nothing stored".to_string(),
            };
            let related: Vec<String> = out
                .related
                .iter()
                .filter(|e| e.id != out.entry_id)
                .map(fmt_entry)
                .collect();
            if related.is_empty() {
                format!("{head}\n{}", policy.describe())
            } else {
                format!(
                    "{head}\n{}\nrelated existing memory:\n{}",
                    policy.describe(),
                    related.join("\n")
                )
            }
        }
        Err(e) => format!("error: {e}"),
    }
}

pub fn tool_read(args: &serde_json::Value) -> String {
    let mem = CuratedMemory::load();
    let layer = args["layer"].as_str().and_then(Layer::parse);
    let limit = args["limit"].as_u64().unwrap_or(10) as usize;
    let query = args["query"].as_str().unwrap_or("");
    let policy = MemoryPolicy::from_args(args, query);
    let entries = mem.read_with(
        query,
        layer,
        limit.min(50),
        crate::utils::now_ms(),
        args["scope"].as_str().unwrap_or(""),
        args["topic"].as_str().unwrap_or(""),
        policy,
    );
    if entries.is_empty() {
        return format!("no curated memory matches\n{}", policy.describe());
    }
    format!(
        "{}\n{}",
        entries.iter().map(fmt_entry).collect::<Vec<_>>().join("\n"),
        policy.describe()
    )
}

pub fn tool_promote(args: &serde_json::Value) -> String {
    let Some(id) = args["id"].as_u64() else {
        return "error: memory_promote needs the fast entry id".into();
    };
    let mut mem = CuratedMemory::load();
    match mem.promote(
        id,
        args["author"].as_str().unwrap_or(""),
        crate::utils::now_ms(),
    ) {
        Ok(out) => format!(
            "promoted #{} to slow memory as #{} (no expiry)",
            id, out.entry_id
        ),
        Err(e) => format!("error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "helix-curated-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn insert_duplicate_supersede_and_related() {
        let path = scratch("curator.json");
        let mut mem = CuratedMemory::load_from(&path);
        let now = 1_000_000;

        let out = mem
            .write_fast(
                "voice box emoji",
                "strip emoji before TTS or audiocpp 500s",
                "Vera",
                None,
                now,
            )
            .unwrap();
        assert_eq!(out.action, CuratorAction::Inserted);

        // Exact duplicate (case/punctuation-insensitive): no write.
        let dup = mem
            .write_fast(
                "Voice box emoji!",
                "Strip emoji before TTS, or audiocpp 500s.",
                "Radar",
                None,
                now,
            )
            .unwrap();
        assert_eq!(dup.action, CuratorAction::Duplicate);
        assert_eq!(dup.entry_id, out.entry_id);

        // Same cue, new implication: supersedes, history kept.
        let sup = mem
            .write_fast(
                "voice box emoji",
                "emoji stripped in Helix since PR 140",
                "Vera",
                None,
                now + 1,
            )
            .unwrap();
        assert_eq!(sup.action, CuratorAction::Superseded(out.entry_id));
        let live = mem.read("voice box emoji", None, 10, now + 2);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].id, sup.entry_id);

        // Similar cue: inserted, related surfaced to the writer.
        let rel = mem
            .write_fast(
                "voice box latency",
                "first speak after restart is slow",
                "Sentinel",
                None,
                now + 3,
            )
            .unwrap();
        assert_eq!(rel.action, CuratorAction::Inserted);
        assert!(rel.related.iter().any(|e| e.id == sup.entry_id));

        // Reload: state survives, ids continue.
        let mut reloaded = CuratedMemory::load_from(&path);
        assert_eq!(reloaded.read("", None, 10, now + 4).len(), 2);
        let next = reloaded
            .write_fast("new cue", "new fact", "Rook", None, now + 5)
            .unwrap();
        assert!(next.entry_id > rel.entry_id);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fast_expires_slow_promotion_never_does() {
        let path = scratch("expiry.json");
        let mut mem = CuratedMemory::load_from(&path);
        let now = 1_000_000;
        let short = mem
            .write_fast("temp fact", "gone tomorrow", "Vera", Some(1), now)
            .unwrap();
        let keep = mem
            .write_fast(
                "standing order",
                "finance stays local-only",
                "Rook",
                Some(1),
                now,
            )
            .unwrap();
        let promoted = mem.promote(keep.entry_id, "Rook", now).unwrap();

        let later = now + 2 * DAY_MS;
        let live = mem.read("", None, 10, later);
        assert_eq!(live.len(), 1, "expired fast entry must not surface");
        assert_eq!(live[0].id, promoted.entry_id);
        assert_eq!(live[0].layer, Layer::Slow);

        // Promoting slow or expired entries is refused.
        assert!(mem.promote(promoted.entry_id, "Rook", later).is_err());
        assert!(mem.promote(short.entry_id, "Vera", later).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn conflict_validity_is_scoped_and_policy_driven() {
        let path = scratch("validity.json");
        let mut mem = CuratedMemory::load_from(&path);
        let now = 1_000_000;
        let pol = MemoryPolicy::default();
        let a = mem
            .write_fast_with(
                "home address",
                "700 Knepp Rd",
                "Vera",
                None,
                now,
                "john",
                "",
                pol,
            )
            .unwrap();
        // Same cue, different scope: does NOT invalidate.
        let b = mem
            .write_fast_with(
                "home address",
                "ranch bunkhouse",
                "Radar",
                None,
                now,
                "work",
                "",
                pol,
            )
            .unwrap();
        assert_eq!(b.action, CuratorAction::Inserted);
        assert_eq!(mem.read("home address", None, 10, now).len(), 2);
        // Same cue+scope, newer fact: old invalidated, history kept.
        let c = mem
            .write_fast_with(
                "home address",
                "moved: new place",
                "Vera",
                None,
                now + 1,
                "john",
                "",
                pol,
            )
            .unwrap();
        assert_eq!(c.action, CuratorAction::Superseded(a.entry_id));
        let john = mem.read_with("home address", None, 10, now + 2, "john", "", pol);
        assert!(john.iter().all(|e| e.id != a.entry_id));
        assert!(john.iter().any(|e| e.id == c.entry_id && e.valid));
        // keep_both: one-to-many facts coexist.
        let keep = MemoryPolicy {
            conflict: ConflictMode::KeepBoth,
            ..pol
        };
        mem.write_fast_with(
            "inverters",
            "Enphase IQ8H",
            "Sentinel",
            None,
            now,
            "",
            "",
            keep,
        )
        .unwrap();
        mem.write_fast_with(
            "inverters",
            "SG string inverter",
            "Sentinel",
            None,
            now,
            "",
            "",
            keep,
        )
        .unwrap();
        assert_eq!(mem.read("inverters", None, 10, now).len(), 2);
        // no_write and summary_only writing modes.
        let skip = MemoryPolicy {
            writing: WritingMode::NoWrite,
            ..pol
        };
        assert_eq!(
            mem.write_fast_with("junk", "junk", "Vera", None, now, "", "", skip)
                .unwrap()
                .action,
            CuratorAction::Skipped
        );
        let sum = MemoryPolicy {
            writing: WritingMode::SummaryOnly,
            ..pol
        };
        let s = mem
            .write_fast_with(
                "long note",
                "First fact stands. Then pages of detail follow here.",
                "Vera",
                None,
                now,
                "",
                "",
                sum,
            )
            .unwrap();
        let got = mem.read("long note", None, 10, now);
        assert_eq!(got[0].id, s.entry_id);
        assert_eq!(got[0].implication, "First fact stands.");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hybrid_retrieval_and_exact_label() {
        let path = scratch("hybrid.json");
        let mut mem = CuratedMemory::load_from(&path);
        let now = 1_000_000;
        mem.write_fast(
            "coffee",
            "Commander needs coffee before terminal work",
            "Vera",
            None,
            now,
        )
        .unwrap();
        mem.write_fast(
            "terminal colours",
            "dark theme everywhere",
            "Radar",
            None,
            now,
        )
        .unwrap();
        // Lexical hit inside implication, not just cue.
        let got = mem.read("coffee terminal", None, 10, now);
        assert_eq!(got[0].cue, "coffee");
        // Topic derived from cue and filterable.
        assert_eq!(got[0].topic, "coffee");
        assert_eq!(
            mem.read_with("", None, 10, now, "", "coffee", MemoryPolicy::default())
                .len(),
            1
        );
        // Exact label: partial cue does not answer.
        let exact = MemoryPolicy::route("exact: \"coffee\"");
        assert_eq!(
            mem.read_with("\"coffee\"", None, 10, now, "", "", exact)
                .len(),
            1
        );
        assert!(
            mem.read_with("\"coff\"", None, 10, now, "", "", exact)
                .is_empty()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn old_store_without_validity_fields_loads() {
        let path = scratch("old.json");
        std::fs::write(&path, r#"{"next_id":2,"entries":[{"id":1,"layer":"fast","cue":"coffee","implication":"brew first","author":"Vera","at_ms":1000000}]}"#).unwrap();
        let mem = CuratedMemory::load_from(&path);
        let got = mem.read("coffee", None, 10, 1_000_001);
        assert_eq!(got.len(), 1);
        assert!(got[0].valid);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_ranks_cue_match_and_slow_first() {
        let path = scratch("rank.json");
        let mut mem = CuratedMemory::load_from(&path);
        let now = 1_000_000;
        mem.write_fast(
            "network capture log",
            "hourly line in logs",
            "Sentinel",
            None,
            now,
        )
        .unwrap();
        let slow_src = mem
            .write_fast(
                "network security",
                "low profile outside, full control local",
                "Rook",
                None,
                now,
            )
            .unwrap();
        mem.promote(slow_src.entry_id, "Rook", now).unwrap();
        let got = mem.read("network", None, 10, now);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].layer, Layer::Slow);
        let fast_only = mem.read("network", Some(Layer::Fast), 10, now);
        assert_eq!(fast_only.len(), 1);
        assert!(mem.read("unrelated zebra", None, 10, now).is_empty());
        let _ = std::fs::remove_file(&path);
    }
}
