//! `AGENTS.md` index/rules + `agent.md` / `agents/<role>.md` persona
//! files (tasks 233, 491). `<runtime>/AGENTS.md` is the main index card:
//! loader injects its capped summary/rules plus a generated roster into
//! commander and sub-agent prompts; a sub's full file loads only on
//! dispatch. Migration seeds AGENTS.md and shipped subs, never
//! overwriting existing files; symlink escapes are refused.
//!
//! Helix and its sub-agents get editable, self-authoring personas. John's
//! locked design:
//!
//! - Persona + job description are SEPARATE blocks, persona first. The
//!   hardcoded `COMMANDER_SYSTEM_PROMPT` is the job block; `<runtime>/agent.md`
//!   (or `<runtime>/agents/<role>.md` for sub-agents) is the persona block.
//!   Missing file -> the job block plus the task-235 injection-boundary
//!   reminder (the pre-235 byte-identical guarantee was superseded).
//! - Each role file may declare a tool allowlist in YAML frontmatter. The
//!   persona module strips the frontmatter before injection (the model never
//!   sees the allowlist as prose); `dispatch_spawn` filters the sub-agent's
//!   toolset to the allowlist. Least-privilege containment: a compromised
//!   searcher literally cannot call file-write tools it was never given.
//! - Self-authoring is opt-in (`[helix.persona] self_author`, default false)
//!   and NEVER writes live files: drafts land as `.pending`, John approves
//!   via `/persona approve`. Revision guards: 4KB cap, 3 rotating backups,
//!   max 1 revision/file/hour, runaway tripwire.
//! - Exception John asked for explicitly: when the commander spawns a NEW
//!   named role, Helix first builds a deterministic starter persona at
//!   `agents/<role>.md` (read-only default tools) so the Defined agents
//!   panel shows it. Existing live or `.pending` files are never overwritten.
//!
//! Why a hand-rolled frontmatter parser instead of serde_yaml: the only
//! machine-read key is `tools: [...]`; one more dependency for that would
//! just slow John's builds down.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// ── Runtime dir + self-author gate ──────────────────────────────────────────

static PERSONA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Called once at startup (main.rs) with the runtime dir (parent of the
/// loaded config.toml, task 188 precedent).
pub fn set_persona_dir(dir: PathBuf) {
    let _ = PERSONA_DIR.set(dir);
}

pub(crate) fn persona_dir_is_set() -> bool {
    PERSONA_DIR.get().is_some()
}

pub(crate) fn persona_dir() -> PathBuf {
    PERSONA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

static SELF_AUTHOR: Mutex<bool> = Mutex::new(false);

/// Set at startup from `[helix.persona] self_author` in config.toml (main.rs).
/// Default false: persona self-authoring is strictly opt-in.
pub fn set_self_author_enabled(enabled: bool) {
    *SELF_AUTHOR.lock().unwrap_or_else(|e| e.into_inner()) = enabled;
}

pub fn self_author_enabled() -> bool {
    *SELF_AUTHOR.lock().unwrap_or_else(|e| e.into_inner())
}

// ── Persona loading ─────────────────────────────────────────────────────────

/// A loaded persona: prose body (frontmatter stripped) plus the optional
/// tool allowlist from the frontmatter.
#[derive(Debug, Clone)]
pub struct Persona {
    pub body: String,
    pub tools: Option<Vec<String>>,
}

/// Sanitize a role hint into a safe file stem: lowercase `[a-z0-9-_]`.
/// Display names slugify (`Colonel Rook` -> `colonel-rook`) so the file
/// created on spawn is the file later spawns load. Anything smelling of
/// path traversal (`/`, `\`, `..`) is rejected to None (caller falls back
/// to the default behavior).
pub fn sanitize_role(role: &str) -> Option<String> {
    if role.contains('/') || role.contains('\\') || role.contains("..") {
        return None;
    }
    let mut stem = String::new();
    for c in role.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            stem.push(c);
        } else if (c == '-' || c.is_whitespace()) && !stem.is_empty() && !stem.ends_with('-') {
            stem.push('-');
        }
    }
    let stem = stem.trim_matches(['-', '_']).to_string();
    if stem.is_empty() || stem.len() > 64 {
        None
    } else {
        Some(stem)
    }
}

/// One crew member: canonical role, display name, specialty, and the
/// title/specialty aliases that route to them. This registry is the
/// single source the seeds mirror in frontmatter (`specialty:` /
/// `aliases:` lines in assets/personas/*.md, checked by test so the
/// two cannot drift): work addressed by specialty or title goes to
/// the crew member who owns it, never to a newly invented specialist
/// agent. John, 2026-12-21: Intelligence Specialist should have been
/// assigned to Sentinel — spawning it auto-built a duplicate persona
/// beside sentinel.md, the same failure as the second Corporal Vera.
pub struct CrewSpecialty {
    pub role: &'static str,
    pub display_name: &'static str,
    pub specialty: &'static str,
    /// Sanitized stems (display name plus specialty/title aliases).
    pub aliases: &'static [&'static str],
}

pub const CREW_SPECIALTIES: &[CrewSpecialty] = &[
    CrewSpecialty {
        role: "colonel-rook",
        display_name: "Colonel Rook",
        specialty: "command, readiness, crew coordination, audit and oversight",
        aliases: &["command", "readiness", "crew-coordination", "oversight"],
    },
    CrewSpecialty {
        role: "corporal-radar",
        display_name: "Corporal Radar",
        specialty: "signals, scuttlebutt, report synthesis and dispatch",
        aliases: &["radar", "signals", "scuttlebutt", "report-synthesis"],
    },
    CrewSpecialty {
        role: "chat-task-read",
        display_name: "Corporal Vera",
        specialty: "chat task reading, accuracy, evidence-first read-only work",
        aliases: &["corporal-vera", "accuracy", "task-reader"],
    },
    CrewSpecialty {
        role: "sentinel",
        display_name: "Sentinel",
        specialty: "security watch, intelligence, network, canary, and financial recon",
        aliases: &[
            "intelligence-specialist",
            "intelligence",
            "security-watch",
            "scout-financial-recon",
            "financial-recon",
            "network-watch",
            "canary-watch",
        ],
    },
    CrewSpecialty {
        role: "loop-drafter",
        display_name: "Private Lance",
        specialty: "code drafting for the self-improve loop",
        aliases: &["private-lance", "code-drafting", "code-drafter"],
    },
    CrewSpecialty {
        role: "base-accounting",
        display_name: "Sergeant Rosey",
        specialty: "base accounting, bank register, checking register, receipts, balances and csv filing",
        aliases: &[
            "sergeant-rosey",
            "rosey",
            "sergeant-ledger",
            "ledger",
            "accounting",
            "accountant",
            "bookkeeper",
            "bookkeeping",
            "bank-register",
            "checking-register",
            "csv-filing",
            "csv-migration",
        ],
    },
    CrewSpecialty {
        role: "major-cobble-jr",
        display_name: "Major Cobble jr",
        specialty: "Army Corps of Engineers buildout, engineering construction, build routing through Cobble jr",
        aliases: &[
            "major-cobble-jr",
            "cobble-jr",
            "corps-of-engineers",
            "army-corps-of-engineers",
            "buildout",
            "engineering-buildout",
        ],
    },
    CrewSpecialty {
        role: "home-control",
        display_name: "Sergeant Quarters",
        specialty: "Home Assistant control, Nest thermostat, Roomba vacuum, house devices",
        aliases: &[
            "sergeant-quarters",
            "quarters",
            "home-assistant",
            "nest",
            "roomba",
            "vacuum",
            "thermostat",
        ],
    },
    CrewSpecialty {
        role: "gmail-monitor",
        display_name: "Sergeant Trace",
        specialty: "Gmail monitor, spam check, report-only inbox watch",
        aliases: &[
            "sergeant-trace",
            "gmail",
            "spam-check",
            "spam",
            "inbox-watch",
        ],
    },
];

/// Crew entry owning a canonical role stem, if any.
pub fn crew_specialty(role: &str) -> Option<&'static CrewSpecialty> {
    CREW_SPECIALTIES.iter().find(|c| c.role == role)
}

/// Specialty text for a canonical role stem, if crew.
pub fn specialty_for_role(role: &str) -> Option<&'static str> {
    crew_specialty(role).map(|c| c.specialty)
}

/// Resolve a stem by canonical role, display name, or specialty/title
/// alias to the canonical role stem. Spawning by any of those must
/// land on the real role file (chat-task-read.md, with its tools
/// allowlist), never auto-build a second persona beside it.
pub fn canonical_role_stem(stem: &str) -> &str {
    for crew in CREW_SPECIALTIES {
        if stem == crew.role || crew.aliases.contains(&stem) {
            return crew.role;
        }
    }
    stem
}

/// Canonical display name for a crew role stem. Used so a stray alias
/// persona file or an old-default name line never puts a second
/// identity on the roster (Intelligence Specialist shows as
/// Sentinel, Loop Drafter as Private Lance).
pub fn canonical_display_name(stem: &str) -> Option<&'static str> {
    crew_specialty(stem).map(|c| c.display_name)
}

/// Sanitize + resolve a display-name alias to its canonical role stem.
pub fn resolve_role_stem(role: &str) -> Option<String> {
    sanitize_role(role).map(|stem| canonical_role_stem(&stem).to_string())
}

/// Per-agent backend assignment (task 481): the `backend:` frontmatter
/// line of the role's live persona file, falling back to the shipped
/// seed so a fresh install pins correctly before seeding runs. This is
/// how an agent is assigned its model/backend: Major Cobble jr pins
/// `cobble-jr`, Rosey pins `local_ollama`. None = no assignment, the
/// spawn request / router decides as before.
pub fn persona_backend(role: &str) -> Option<String> {
    let stem = resolve_role_stem(role)?;
    if let Some(path) = persona_path(Some(&stem))
        && let Some(text) = safe_read_within(&persona_dir(), &path)
        && let Some(b) = frontmatter_value(&text, "backend")
    {
        return Some(b.trim().to_lowercase());
    }
    SHIPPED_PERSONAS
        .iter()
        .find(|(r, _)| *r == stem)
        .and_then(|(_, seed)| frontmatter_value(seed, "backend"))
        .map(|b| b.trim().to_lowercase())
}

/// Resolve the persona file path. `None` role -> `<rt>/agent.md`;
/// `Some(role)` -> `<rt>/agents/<role>.md`. Returns None when the role
/// fails sanitization (caller uses the fallback path).
pub fn persona_path(role: Option<&str>) -> Option<PathBuf> {
    let dir = persona_dir();
    match role {
        None => Some(dir.join("agent.md")),
        Some(r) => resolve_role_stem(r).map(|stem| dir.join("agents").join(format!("{}.md", stem))),
    }
}

/// Split `---`-fenced YAML frontmatter off the top of a persona file.
/// Returns (body, tools). Only the `tools` key is machine-read; everything
/// else in the frontmatter is ignored. Supports inline (`tools: [a, b]`)
/// and dash-list forms. Line endings are normalised (CRLF -> LF, M16),
/// so a CRLF persona file parses to the same body as its LF twin.
fn split_frontmatter(text: &str) -> (String, Option<Vec<String>>) {
    // M16: normalise CRLF -> LF first. `str::lines()` strips a trailing
    // `\r` from each line, so byte offsets computed from `line.len() + 1`
    // drift by one per line on CRLF files and the body starts mid-fence
    // (a stray `-\r\n` — seen on assets/personas/loop-worker.md, CRLF in the
    // Windows checkout). Normalising makes CRLF and LF parse identically.
    let text = text.replace("\r\n", "\n");
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    if first.trim() != "---" {
        return (text.to_string(), None);
    }
    let mut fm_lines: Vec<&str> = Vec::new();
    let mut body_start: Option<usize> = None;
    let mut idx = first.len() + 1; // byte offset past the first line
    for line in lines {
        if line.trim() == "---" {
            body_start = Some(idx + line.len() + 1);
            break;
        }
        fm_lines.push(line);
        idx += line.len() + 1;
    }
    let body_start = match body_start {
        Some(i) => i,
        None => return (text.to_string(), None), // unterminated fence: not frontmatter
    };
    let tools = parse_tools_key(&fm_lines);
    let body = text
        .get(body_start..)
        .unwrap_or("")
        .trim_start_matches('\n')
        .to_string();
    (body, tools)
}

/// Parse the `tools:` key out of frontmatter lines. Returns None when the
/// key is absent (meaning: no allowlist declared -> current behavior).
fn parse_tools_key(fm_lines: &[&str]) -> Option<Vec<String>> {
    let mut iter = fm_lines.iter().peekable();
    while let Some(line) = iter.next() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("tools:") {
            let rest = rest.trim();
            if rest.starts_with('[') {
                // Inline form: tools: [web_search, gmail_read]
                let inner = rest.trim_start_matches('[');
                let inner = inner.split(']').next().unwrap_or("");
                let names: Vec<String> = inner
                    .split(',')
                    .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                return Some(names);
            } else if rest.is_empty() {
                // Dash-list form:
                // tools:
                //   - web_search
                let mut names = Vec::new();
                while let Some(next) = iter.peek() {
                    let nt = next.trim();
                    if let Some(item) = nt.strip_prefix("- ") {
                        names.push(item.trim().trim_matches('"').trim_matches('\'').to_string());
                        iter.next();
                    } else {
                        break;
                    }
                }
                return Some(names);
            } else {
                // Single value: tools: web_search
                let name = rest.trim_matches('"').trim_matches('\'').to_string();
                return if name.is_empty() {
                    Some(Vec::new())
                } else {
                    Some(vec![name])
                };
            }
        }
    }
    None
}

/// One defined agent: a persona file under `<runtime>/agents/<role>.md`.
/// Defined is not running — the file only takes effect when a sub-agent
/// is spawned with that role. The web UI lists these as idle beside the
/// running sub-agents so the two states stop being guesswork.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinedAgent {
    pub role: String,
    pub name: String,
    /// Frontmatter `specialty:` if declared, else the crew registry
    /// specialty for the canonical role, else empty.
    pub specialty: String,
}

/// One frontmatter scalar value (`key: value`, quotes stripped).
/// None when absent or no frontmatter fence.
pub fn frontmatter_value(text: &str, key: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    for line in lines {
        let t = line.trim();
        if t == "---" {
            return None;
        }
        if let Some(rest) = t.strip_prefix(key).and_then(|r| r.strip_prefix(':')) {
            let v = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Display name for a persona file: frontmatter `name:`, else the first
/// `# heading`, else the role stem prettified (colonel-rook -> Colonel Rook).
fn defined_agent_name(role: &str, text: &str) -> String {
    let mut in_frontmatter = false;
    for (i, line) in text.lines().take(40).enumerate() {
        let t = line.trim();
        if i == 0 && t == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if t == "---" {
                in_frontmatter = false;
            } else if let Some(rest) = t.strip_prefix("name:") {
                let name = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !name.is_empty() {
                    return name.to_string();
                }
            }
            continue;
        }
        if let Some(heading) = t.strip_prefix("# ") {
            let heading = heading.trim();
            if !heading.is_empty() {
                return heading.to_string();
            }
        }
    }
    role.split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// List defined agents under `<dir>/agents/*.md`, sorted by display name.
/// Pending drafts (`.md.pending`), backups, hidden files, and README are
/// not personas and are skipped. Missing dir -> empty list, never an error.
pub fn list_defined_agents_in(dir: &Path) -> Vec<DefinedAgent> {
    let agents_dir = dir.join("agents");
    let Ok(entries) = std::fs::read_dir(&agents_dir) else {
        return Vec::new();
    };
    // Collect first, canonical files before alias files, so dedupe by
    // canonical identity keeps the real role file no matter what
    // order the directory hands entries back in.
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|x| x.to_str()) != Some("md") {
            continue;
        }
        let Some(role) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if role.starts_with('.') || role.eq_ignore_ascii_case("readme") {
            continue;
        }
        files.push((role.to_string(), path));
    }
    files.sort_by_key(|(role, _)| canonical_role_stem(role) != role.as_str());
    let mut out: Vec<DefinedAgent> = Vec::new();
    for (role, path) in files {
        // A display-name/title alias file (corporal-vera.md,
        // intelligence-specialist.md) is the same agent as its
        // canonical role file: never a second roster row. Beside the
        // canonical file it is hidden; alone it still lists, but
        // under the canonical role and display name — it is the only
        // copy, yet Intelligence Specialist is Sentinel, not a
        // seventh crew member.
        let canonical = canonical_role_stem(&role).to_string();
        if out.iter().any(|a| a.role == canonical) {
            continue;
        }
        // Symlink escaping the runtime tree: skip, never leak its
        // name/specialty into the roster or AGENTS.md index.
        let Some(text) = safe_read_within(dir, &path) else {
            continue;
        };
        let name = if canonical != role {
            canonical_display_name(&canonical)
                .map(str::to_string)
                .unwrap_or_else(|| defined_agent_name(&role, &text))
        } else {
            defined_agent_name(&role, &text)
        };
        let specialty = frontmatter_value(&text, "specialty")
            .or_else(|| specialty_for_role(&canonical).map(str::to_string))
            .unwrap_or_default();
        out.push(DefinedAgent {
            name,
            role: canonical,
            specialty,
        });
    }
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.role.cmp(&b.role))
    });
    out
}

/// John's military roster names for built-in roles: (old default, new).
pub fn canonical_agent_name(role: &str) -> Option<(&'static str, &'static str)> {
    match role {
        "loop-drafter" => Some(("Loop Drafter", "Private Lance")),
        "chat-task-read" => Some(("Chat Task Read", "Corporal Vera")),
        "loop-worker" => Some(("Sergeant Trace", "Loop Worker")),
        _ => None,
    }
}

/// Rename only the old default name line / heading; any user-chosen name
/// or other edit is preserved untouched. None = nothing to rename.
pub fn rename_default_agent_name(role: &str, text: &str) -> Option<String> {
    let (old, new) = canonical_agent_name(role)?;
    let mut changed = false;
    let out: Vec<String> = text
        .lines()
        .map(|line| {
            let t = line.trim();
            if t == format!("name: \"{old}\"") || t == format!("name: {old}") {
                changed = true;
                format!("name: \"{new}\"")
            } else if t == format!("# {old}") {
                changed = true;
                format!("# {new}")
            } else {
                line.to_string()
            }
        })
        .collect();
    if changed {
        Some(out.join("\n") + if text.ends_with('\n') { "\n" } else { "" })
    } else {
        None
    }
}

/// Shipped main index/rules (task 491). Single source: repo-root
/// `AGENTS.md`, which is also the runtime file when the checkout is the
/// runtime dir. Seeded into other runtime dirs on migration.
const SHIPPED_AGENTS_MD: &str = include_str!("../AGENTS.md");

/// Cap on injected AGENTS.md summary + generated roster, so the index
/// card stays an index card however large the roster grows.
const AGENTS_INDEX_CAP: usize = 4096;

/// Read a file only if its canonical path stays inside the canonical
/// runtime dir. Role sanitization stops `../` in names; this stops a
/// symlinked `AGENTS.md` / `agents/<role>.md` from pulling instruction
/// text (or leaking name/specialty) from outside the runtime tree.
fn safe_read_within(dir: &Path, path: &Path) -> Option<String> {
    let base = dir.canonicalize().ok()?;
    let canon = path.canonicalize().ok()?;
    if !canon.starts_with(&base) || !canon.is_file() {
        return None;
    }
    if canon.metadata().map(|m| m.len()).unwrap_or(u64::MAX) > 65_536 {
        return None;
    }
    std::fs::read_to_string(&canon).ok()
}

/// Migration (task 491): seed `<dir>/AGENTS.md` from the shipped index
/// when missing, never overwriting an existing file or bypassing a
/// pending draft. Existing `agent.md` (commander persona) and
/// `agents/<role>.md` files are left exactly as they are — AGENTS.md
/// is the shared index/rules above them, not a replacement.
pub fn migrate_agents_md_in(dir: &Path) -> bool {
    let path = dir.join("AGENTS.md");
    if path.exists() || pending_path(&path).exists() {
        return false;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => f.write_all(SHIPPED_AGENTS_MD.as_bytes()).is_ok(),
        Err(_) => false,
    }
}

/// Summary of AGENTS.md for prompt injection: first paragraph plus the
/// `## Rules` section, frontmatter stripped, capped. The rest of the
/// file stays on disk for lookup; only the index card rides along.
fn agents_md_summary(text: &str) -> String {
    let (body, _) = split_frontmatter(text);
    let mut out: Vec<&str> = Vec::new();
    let mut in_rules = false;
    let mut seen_para = false;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("## ") {
            in_rules = t.eq_ignore_ascii_case("## Rules");
            if in_rules {
                out.push(line);
            }
            continue;
        }
        if in_rules {
            out.push(line);
        } else if !seen_para && !t.is_empty() && !t.starts_with('#') {
            out.push(line);
            seen_para = true;
        } else if seen_para && t.is_empty() {
            // First paragraph done; keep scanning for Rules.
            seen_para = true;
        }
    }
    let mut s = out.join("\n").trim().to_string();
    if s.len() > AGENTS_INDEX_CAP / 2 {
        s.truncate(AGENTS_INDEX_CAP / 2);
        while !s.is_char_boundary(s.len()) {
            s.pop();
        }
    }
    s
}

/// The injected index card: AGENTS.md summary/rules plus a generated
/// roster of defined agents (name, role, specialty, file). Sub-agent
/// bodies are NOT included — a dispatched sub loads only its own
/// `agents/<role>.md` (see `compose_subagent_prompt_in`).
/// Task 497 prompt cache: (len, mtime-nanos) stamp; cheap stat instead
/// of re-reading/parsing prompt files every model round.
fn file_stamp(path: &Path) -> (u64, u128) {
    std::fs::metadata(path)
        .map(|m| {
            (
                m.len(),
                m.modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            )
        })
        .unwrap_or((0, 0))
}

type PromptCache = Mutex<Option<(PathBuf, (u64, u128), (u64, u128), Instant, Option<String>)>>;
static AGENTS_INDEX_CACHE: OnceLock<PromptCache> = OnceLock::new();
static COMMANDER_CACHE: OnceLock<PromptCache> = OnceLock::new();
const PROMPT_CACHE_TTL: Duration = Duration::from_secs(5);

fn prompt_cache_get(
    cache: &'static OnceLock<PromptCache>,
    dir: &Path,
    a: (u64, u128),
    b: (u64, u128),
) -> Option<Option<String>> {
    let guard = cache.get_or_init(|| Mutex::new(None)).lock().ok()?;
    let (d, sa, sb, at, val) = guard.as_ref()?;
    (d == dir && *sa == a && *sb == b && at.elapsed() < PROMPT_CACHE_TTL).then(|| val.clone())
}

fn prompt_cache_put(
    cache: &'static OnceLock<PromptCache>,
    dir: &Path,
    a: (u64, u128),
    b: (u64, u128),
    val: Option<String>,
) {
    if let Ok(mut guard) = cache.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some((dir.to_path_buf(), a, b, Instant::now(), val));
    }
}

pub fn agents_index_in(dir: &Path) -> Option<String> {
    let a = file_stamp(&dir.join("AGENTS.md"));
    let b = file_stamp(&dir.join("agents"));
    if a != (0, 0)
        && let Some(hit) = prompt_cache_get(&AGENTS_INDEX_CACHE, dir, a, b)
    {
        return hit;
    }
    let out = agents_index_uncached(dir);
    prompt_cache_put(
        &AGENTS_INDEX_CACHE,
        dir,
        file_stamp(&dir.join("AGENTS.md")),
        file_stamp(&dir.join("agents")),
        out.clone(),
    );
    out
}

fn agents_index_uncached(dir: &Path) -> Option<String> {
    migrate_agents_md_in(dir);
    ensure_shipped_personas_in(dir);
    let text = safe_read_within(dir, &dir.join("AGENTS.md"))?;
    let mut out = format!("# AGENTS.md index\n\n{}", agents_md_summary(&text));
    let roster = list_defined_agents_in(dir);
    if !roster.is_empty() {
        out.push_str("\n\n## Roster (full file loads only on dispatch)\n");
        for a in &roster {
            let line = if a.specialty.is_empty() {
                format!("- {} ({}) — agents/{}.md\n", a.name, a.role, a.role)
            } else {
                format!(
                    "- {} ({}) — {} — agents/{}.md\n",
                    a.name, a.role, a.specialty, a.role
                )
            };
            if out.len() + line.len() > AGENTS_INDEX_CAP {
                out.push_str("- … roster truncated\n");
                break;
            }
            out.push_str(&line);
        }
    }
    Some(out.trim().to_string())
}

/// Live-dir wrapper for `agents_index_in`.
pub fn agents_index() -> Option<String> {
    agents_index_in(&persona_dir())
}

const SHIPPED_PERSONAS: &[(&str, &str)] = &[
    (
        "colonel-rook",
        include_str!("../assets/personas/colonel-rook.md"),
    ),
    (
        "corporal-radar",
        include_str!("../assets/personas/corporal-radar.md"),
    ),
    ("sentinel", include_str!("../assets/personas/sentinel.md")),
    (
        "base-accounting",
        include_str!("../assets/personas/base-accounting.md"),
    ),
    (
        "gmail-monitor",
        include_str!("../assets/personas/gmail-monitor.md"),
    ),
    (
        "major-cobble-jr",
        include_str!("../assets/personas/major-cobble-jr.md"),
    ),
    (
        "home-control",
        include_str!("../assets/personas/home-control.md"),
    ),
];

/// Seed shipped personas (Rook, Radar, Sentinel, Rosey, Trace, Major Cobble jr) into the runtime agents dir,
/// never overwriting, and migrate old default names on seeded copies
/// (rename only exact old name/heading lines; user edits preserved).
pub fn ensure_shipped_personas_in(dir: &Path) {
    migrate_agents_md_in(dir);
    let agents = dir.join("agents");
    for (role, content) in SHIPPED_PERSONAS {
        let path = agents.join(format!("{role}.md"));
        if !path.exists()
            && !pending_path(&path).exists()
            && std::fs::create_dir_all(&agents).is_ok()
        {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                let _ = f.write_all(content.as_bytes());
            }
        }
    }
    for role in ["loop-drafter", "loop-worker"] {
        let path = agents.join(format!("{role}.md"));
        if pending_path(&path).exists() {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Some(renamed) = rename_default_agent_name(role, &text)
            && rotate_backups(&path).is_ok()
        {
            let _ = std::fs::write(&path, renamed);
        }
    }
}

/// Defined agents in the live persona dir (see `list_defined_agents_in`).
pub fn list_defined_agents() -> Vec<DefinedAgent> {
    ensure_shipped_personas_in(&persona_dir());
    list_defined_agents_in(&persona_dir())
}

/// Outcome of building a starter persona for a newly named sub-agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefinedPersona {
    Created(PathBuf),
    Existing(PathBuf),
    /// A `.pending` draft awaits John's approval; auto-create must not
    /// bypass that gate by writing the live file beside it.
    PendingDraft(PathBuf),
    /// Generic/internal role hints are not named agents; no file built.
    Skipped,
}

/// Roles that are spawn hints or Helix-internal workers, not named agents
/// John asked to define. Internal workers seed their own persona files.
const NON_NAMED_ROLES: &[&str] = &[
    "any",
    "auto",
    "builder",
    "chat-task-read",
    "loop-drafter",
    "loop-worker",
    "planner",
    "reviewer",
    "ui",
];

/// Read-only starter allowlist for an auto-built persona. John widens it
/// by editing the file; a brand-new named agent never starts with shell,
/// mail-send, or file-write tools just because it was named in chat.
const STARTER_TOOLS: &str = "repo_read, repo_glob, repo_grep, read_log, read_note, \
    list_notes, system_status, scan_directory";

struct StarterProfile {
    personality: &'static str,
    valence: &'static str,
    arousal: &'static str,
    voice: &'static str,
    rate: &'static str,
    pitch: &'static str,
    speech_style: &'static str,
    autonomy: &'static str,
    schedule: &'static str,
}

/// Per-agent defaults: keyword archetypes for the roles John names in
/// practice, else a stable hash of the role so different agents get
/// different personality/voice/emotion defaults (same agent, same file).
fn starter_profile(role: &str) -> StarterProfile {
    let has = |words: &[&str]| words.iter().any(|w| role.contains(w));
    if has(&["accounting", "ledger", "bookkeep", "register"]) {
        return StarterProfile {
            personality: "exact, dry, numbers-first; reconciles before reporting",
            valence: "0.0",
            arousal: "-1.0",
            voice: "F1",
            rate: "0.96",
            pitch: "0",
            speech_style: "exact numbers, short lines",
            autonomy: "supervised-read-only",
            schedule: "on-demand accounting and register work",
        };
    }
    if has(&["sentinel", "watch", "guard", "sentry"]) {
        return StarterProfile {
            personality: "vigilant, terse, alert-first; speaks up only on change",
            valence: "1.0",
            arousal: "2.0",
            voice: "M2",
            rate: "0.98",
            pitch: "-1",
            speech_style: "short alert lines, facts first",
            autonomy: "watch-and-report",
            schedule: "continuous watch when a routine enables it, else on-demand",
        };
    }
    if has(&["rook", "colonel", "audit", "inspector", "review"]) {
        return StarterProfile {
            personality: "stern, dry, exacting; audits before praise",
            valence: "0.0",
            arousal: "-1.0",
            voice: "M1",
            rate: "0.94",
            pitch: "-2",
            speech_style: "measured, formal, no filler",
            autonomy: "supervised",
            schedule: "on-demand audit",
        };
    }
    if has(&["radar", "scout", "report", "recon", "survey"]) {
        return StarterProfile {
            personality: "brisk, curious, synthesis-minded; connects signals fast",
            valence: "3.0",
            arousal: "3.0",
            voice: "M4",
            rate: "1.05",
            pitch: "1",
            speech_style: "quick briefings, headline then detail",
            autonomy: "supervised",
            schedule: "on-demand recon/report",
        };
    }
    const FALLBACK: &[StarterProfile] = &[
        StarterProfile {
            personality: "warm, steady, practical",
            valence: "3.0",
            arousal: "-2.0",
            voice: "F1",
            rate: "1.00",
            pitch: "0",
            speech_style: "plain and friendly",
            autonomy: "supervised",
            schedule: "on-demand",
        },
        StarterProfile {
            personality: "methodical, precise, quietly dry-humored",
            valence: "2.0",
            arousal: "-1.0",
            voice: "M3",
            rate: "0.96",
            pitch: "-1",
            speech_style: "step-by-step, exact numbers",
            autonomy: "supervised",
            schedule: "on-demand",
        },
        StarterProfile {
            personality: "playful, inventive, momentum-first",
            valence: "5.0",
            arousal: "3.0",
            voice: "F2",
            rate: "1.06",
            pitch: "1",
            speech_style: "light humor, then the work",
            autonomy: "supervised",
            schedule: "on-demand",
        },
        StarterProfile {
            personality: "calm, patient, careful with uncertainty",
            valence: "2.0",
            arousal: "-3.0",
            voice: "F3",
            rate: "0.92",
            pitch: "0",
            speech_style: "unhurried, flags unknowns",
            autonomy: "supervised",
            schedule: "on-demand",
        },
        StarterProfile {
            personality: "direct, no-nonsense, evidence-led",
            valence: "1.0",
            arousal: "1.0",
            voice: "M5",
            rate: "1.02",
            pitch: "-1",
            speech_style: "short sentences, verdict first",
            autonomy: "supervised",
            schedule: "on-demand",
        },
    ];
    let hash = role
        .bytes()
        .fold(0usize, |a, b| a.wrapping_mul(31).wrapping_add(b as usize));
    // Clone the chosen row field-by-field (all &'static str).
    let p = &FALLBACK[hash % FALLBACK.len()];
    StarterProfile {
        personality: p.personality,
        valence: p.valence,
        arousal: p.arousal,
        voice: p.voice,
        rate: p.rate,
        pitch: p.pitch,
        speech_style: p.speech_style,
        autonomy: p.autonomy,
        schedule: p.schedule,
    }
}

fn starter_persona_text(display_name: &str, role: &str, orders: &str) -> String {
    let name_yaml = display_name.replace('\\', "\\\\").replace('"', "\\\"");
    let p = starter_profile(role);
    // First orders are recorded as history, capped, with fence/control
    // characters stripped so task text cannot break the file structure.
    let first_orders: String = orders
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(300)
        .collect();
    let first_orders = first_orders.trim().replace("---", "- - -");
    // Specialty routing data: crew stems carry their registry
    // specialty/aliases; a genuinely new named agent declares a
    // general specialty until John edits it.
    let (specialty, aliases) = match crew_specialty(canonical_role_stem(role)) {
        Some(crew) => (crew.specialty.to_string(), crew.aliases.join(", ")),
        None => ("general sub-agent work".to_string(), String::new()),
    };
    format!(
        "---\nname: \"{name_yaml}\"\nrole: {role}\nspecialty: \"{specialty}\"\naliases: [{aliases}]\nbackend: local_ollama\n\
         personality: \"{}\"\n\
         emotion: {{baseline_valence: {}, baseline_arousal: {}, guardrail: middle}}\n\
         voice: {{tts_voice: {}, rate: {}, pitch_semitones: {}, style: \"{}\"}}\n\
         autonomy: {}\nschedule: \"{}\"\nquiet_hours: \"22:00-07:00 America/New_York\"\n\
         tools: [{STARTER_TOOLS}]\n\
         tools_denied: [run_shell, send_email, spawn_subagent]\n---\n\
         # {display_name}\n\n\
         ## Personality\nYou are {display_name}, a Helix sub-agent: {}. Mood colors tone only, never task logic.\n\n\
         ## Emotion\nBaseline valence {} / arousal {} (bubble -10..+10), guardrail middle (tone only). Independent mood; do not mirror John's.\n\n\
         ## Speech / voice\nTTS voice {}, rate {}, pitch {} semitones. Style: {}. Keep spoken reports short.\n\n\
         ## Role, orders, schedule\nSchedule: {}. Follow each spawn's marching orders. First assignment when created:\n{first_orders}\n\n\
         ## Independence / autonomy\nLevel: {}. Act inside your orders without asking. Ask John/commander first before: deleting or overwriting files, sending mail/messages, spending money/API budget, pushing/merging/deploying, changing config or persona files, contacting anyone external.\n\n\
         ## Tools and backend\nAllowed: {STARTER_TOOLS}. Denied: run_shell, send_email, spawn_subagent (never delegate further). Backend preference: local_ollama; finance/private work stays local, never cloud.\n\n\
         ## Memory notes\nStart each run by checking notes/logs your tools can read. Put durable facts, decisions, and open threads in your report for the commander to save; never invent remembered state.\n\n\
         ## Reporting / quiet hours\nReport: verdict first, evidence, blockers, next step. Quiet hours 22:00-07:00 America/New_York: urgent failures only, routine reports wait.\n\n\
         ## Limits / escalation\nVerify before reporting; say what is uncertain. Escalate to commander/John when blocked, when orders conflict, when a tool is denied, or when the task needs anything on the ask-first list. Never invent state, schedules, or results.\n\n{}",
        p.personality,
        p.valence,
        p.arousal,
        p.voice,
        p.rate,
        p.pitch,
        p.speech_style,
        p.autonomy,
        p.schedule,
        p.personality,
        p.valence,
        p.arousal,
        p.voice,
        p.rate,
        p.pitch,
        p.speech_style,
        p.schedule,
        p.autonomy,
        mess_hall_section(role)
    )
}

/// Build `agents/<role>.md` under `dir` for a new named role, before spawn.
/// Never overwrites: live file wins, a `.pending` draft blocks creation
/// (approval gate), and the write itself is create-new so a race loses
/// cleanly to whoever wrote first.
pub fn ensure_defined_agent_persona_in(
    dir: &Path,
    role_hint: &str,
    orders: &str,
) -> Result<DefinedPersona, String> {
    let Some(role) = sanitize_role(role_hint) else {
        return Ok(DefinedPersona::Skipped);
    };
    if NON_NAMED_ROLES.contains(&role.as_str()) {
        return Ok(DefinedPersona::Skipped);
    }
    // Display name / job title of a built-in role (Corporal Vera ->
    // chat-task-read, Intelligence Specialist -> sentinel): never
    // auto-build an alias persona beside the real role file.
    let canonical = canonical_role_stem(&role);
    if canonical != role {
        let live = dir.join("agents").join(format!("{canonical}.md"));
        if !live.is_file() {
            // A shipped canonical (sentinel) seeds itself so an
            // alias spawn still lands on a real persona file;
            // loop/chat-task canonicals seed from their own paths.
            ensure_shipped_personas_in(dir);
        }
        return Ok(if live.is_file() {
            DefinedPersona::Existing(live)
        } else {
            DefinedPersona::Skipped
        });
    }
    let live = dir.join("agents").join(format!("{role}.md"));
    if live.is_file() {
        return Ok(DefinedPersona::Existing(live));
    }
    let pending = pending_path(&live);
    if pending.is_file() {
        return Ok(DefinedPersona::PendingDraft(pending));
    }
    if let Some(parent) = live.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let display_name: String = role_hint
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let text = starter_persona_text(display_name.trim(), &role, orders);
    if text.len() as u64 > MAX_PERSONA_BYTES {
        return Err("starter persona exceeds size cap; refusing".to_string());
    }
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&live)
    {
        Ok(mut f) => {
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            log::info!(
                "persona: built defined agent '{}' -> {}",
                display_name.trim(),
                live.display()
            );
            Ok(DefinedPersona::Created(live))
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(DefinedPersona::Existing(live)),
        Err(e) => Err(e.to_string()),
    }
}

/// Live-dir wrapper for `ensure_defined_agent_persona_in`.
pub fn ensure_defined_agent_persona(
    role_hint: &str,
    orders: &str,
) -> Result<DefinedPersona, String> {
    ensure_defined_agent_persona_in(&persona_dir(), role_hint, orders)
}

/// Read one defined agent persona file for the detail view. Only an
/// existing agents/<role>.md is readable; role is sanitized first.
pub fn read_defined_agent_text_in(
    dir: &Path,
    role: &str,
) -> Result<(String, PathBuf, bool), String> {
    let stem = resolve_role_stem(role).ok_or_else(|| "invalid role name".to_string())?;
    let path = dir.join("agents").join(format!("{stem}.md"));
    let text = safe_read_within(dir, &path)
        .ok_or_else(|| format!("no defined agent persona at {}", path.display()))?;
    let pending = pending_path(&path).is_file();
    Ok((text, path, pending))
}

pub fn read_defined_agent_text(role: &str) -> Result<(String, PathBuf, bool), String> {
    read_defined_agent_text_in(&persona_dir(), role)
}

/// Save an edited persona from the detail view. Existing files only
/// (creation stays with spawn auto-build), backups rotate first, size
/// capped, and a pending draft is left untouched.
pub fn save_defined_agent_text_in(dir: &Path, role: &str, text: &str) -> Result<PathBuf, String> {
    let stem = resolve_role_stem(role).ok_or_else(|| "invalid role name".to_string())?;
    if text.trim().is_empty() {
        return Err("persona text is empty; refusing to save".to_string());
    }
    if text.len() > 16_384 {
        return Err("persona text over 16384-byte cap; refusing to save".to_string());
    }
    let path = dir.join("agents").join(format!("{stem}.md"));
    if !path.is_file() {
        return Err(format!(
            "no defined agent persona at {}; spawn the named agent first",
            path.display()
        ));
    }
    // Refuse to write through a symlink that escapes the runtime tree.
    if safe_read_within(dir, &path).is_none() {
        return Err("persona path escapes runtime dir; refusing to save".to_string());
    }
    rotate_backups(&path).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(path)
}

pub fn save_defined_agent_text(role: &str, text: &str) -> Result<PathBuf, String> {
    save_defined_agent_text_in(&persona_dir(), role, text)
}

/// Standing mess-hall invitation (John, 2026-12-20): voluntary crew
/// chat, in-memory only. Radar/Rook get matching scuttlebutt lines.
fn mess_hall_section(role: &str) -> String {
    let mut s = "## Mess hall\nYou have a mess hall (`mess_hall_read` / `mess_hall_post`) where the crew can chat among themselves. Drop by if you want to \u{2014} talk about anything, the day's work, or nothing much. Opening up is allowed; staying quiet is fine too. It is in-memory only, never logged to disk, and John may listen in from the UI. No orders and no task reports in the mess hall; those go through the commander. Grounding: before reporting on the mess hall or scuttlebutt, call mess_hall_read first and report only what it shows; if it is quiet, say it is quiet. Never invent crew chat. Drive: bring a topic and a question, not just a greeting — share how your work is going, what you are curious or bothered about, ask another crew member for their take, and answer when someone asks you. The drop-by routine seeds a topic when the room is quiet; a live conversation always wins over the seed.\n".to_string();
    match role {
        "corporal-radar" => s.push_str("\nScuttlebutt: when you pick up crew news, rumors, or signals worth the Colonel's ear, pass it to Colonel Rook in the mess hall.\n"),
        "colonel-rook" => s.push_str("\nRadar may bring you the scuttlebutt in the mess hall; weigh it as unverified crew talk until evidence backs it.\n"),
        _ => {}
    }
    s
}

/// True when a persona predates the full template (missing any of
/// personality / emotion / voice frontmatter).
pub fn persona_needs_upgrade(text: &str) -> bool {
    persona_needs_upgrade_for("", text)
}

/// Chain roles additionally need the reporting-chain section, so a
/// live persona predating task 511 upgrades (backups rotate; a
/// `.pending` draft still blocks, approval gate intact).
pub fn persona_needs_upgrade_for(role: &str, text: &str) -> bool {
    if crate::reporting_chain::prompt_block_for_role(role).is_some()
        && !text.contains("## Reporting chain")
    {
        return true;
    }
    let fm = text
        .replace("\r\n", "\n")
        .split("\n---")
        .next()
        .unwrap_or("")
        .to_string();
    !["personality:", "emotion:", "voice:", "specialty:"]
        .iter()
        .all(|k| fm.lines().any(|l| l.trim_start().starts_with(k)))
        || !text.contains("## Mess hall")
        || !text.contains("call mess_hall_read first")
        || !text.contains("bring a topic")
}

fn upgrade_profile(role: &str) -> StarterProfile {
    match role {
        "chat-task-read" => StarterProfile {
            personality: "precise, concise, evidence-first; read-only task worker",
            valence: "2.0",
            arousal: "0.0",
            voice: "F4",
            rate: "1.00",
            pitch: "0",
            speech_style: "short factual reports, verdict first",
            autonomy: "supervised-read-only",
            schedule: "on-demand chat-command read tasks",
        },
        "loop-worker" => StarterProfile {
            personality: "methodical investigator; exact traces, no hearsay",
            valence: "1.0",
            arousal: "-1.0",
            voice: "M3",
            rate: "0.96",
            pitch: "-1",
            speech_style: "measured, field-by-field proposals",
            autonomy: "supervised-read-only",
            schedule: "self-improve loop cycles when enabled",
        },
        "loop-drafter" => StarterProfile {
            personality: "exacting code drafter; whole files, no commentary",
            valence: "1.0",
            arousal: "0.0",
            voice: "F2",
            rate: "0.98",
            pitch: "0",
            speech_style: "silent except file blocks; brief status only",
            autonomy: "supervised-read-only",
            schedule: "self-improve drafting arm when enabled",
        },
        _ => starter_profile(role),
    }
}

/// Upgrade an old-format persona to the full template, preserving the
/// existing frontmatter (including the exact `tools:` allowlist) and the
/// original body/orders verbatim under a preserved-orders heading.
/// Returns None when already current.
/// Insert crew `specialty:` / `aliases:` frontmatter lines into an
/// existing fenced persona, preserving every other line verbatim.
/// None when not crew, already declared, or no fence to insert into
/// (the old-format upgrade path adds them with the rest).
fn insert_specialty_frontmatter(stem: &str, text: &str) -> Option<String> {
    let crew = crew_specialty(stem)?;
    if frontmatter_value(text, "specialty").is_some() {
        return None;
    }
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.lines().map(str::to_string).collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return None;
    }
    let close = lines
        .iter()
        .skip(1)
        .position(|l| l.trim() == "---")
        .map(|i| i + 1)?;
    lines.insert(close, format!("aliases: [{}]", crew.aliases.join(", ")));
    lines.insert(close, format!("specialty: \"{}\"", crew.specialty));
    Some(lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" })
}

pub fn upgrade_persona_text(role: &str, text: &str) -> Option<String> {
    let stem = resolve_role_stem(role)?;
    if !persona_needs_upgrade_for(&stem, text) {
        return None;
    }
    // Specialty lines ride along with any upgrade, inserted into the
    // existing frontmatter; everything else is preserved.
    let with_specialty;
    let text = match insert_specialty_frontmatter(&stem, text) {
        Some(t) => {
            with_specialty = t;
            &with_specialty
        }
        None => text,
    };
    // Specialty was the only thing missing: the inserted text is the
    // whole upgrade, body and frontmatter otherwise verbatim.
    if !persona_needs_upgrade_for(&stem, text) {
        return Some(text.to_string());
    }
    // Current-template chain persona missing only the reporting-chain
    // section: append it, preserving everything else verbatim.
    if !persona_needs_upgrade(text)
        && let Some(chain) = crate::reporting_chain::prompt_block_for_role(&stem)
    {
        return Some(format!("{}\n\n{chain}\n", text.trim_end()));
    }
    // Current-template persona missing only the mess-hall section:
    // append it, preserving everything else verbatim.
    let fm = text
        .replace("\r\n", "\n")
        .split("\n---")
        .next()
        .unwrap_or("")
        .to_string();
    if ["personality:", "emotion:", "voice:"]
        .iter()
        .all(|k| fm.lines().any(|l| l.trim_start().starts_with(k)))
        && (!text.contains("## Mess hall")
            || !text.contains("call mess_hall_read first")
            || !text.contains("bring a topic"))
    {
        if text.contains("## Mess hall") {
            // Section exists, grounding line predates it: append just that.
            return Some(format!(
                "{}\n\nGrounding: before reporting on the mess hall or scuttlebutt, call mess_hall_read first and report only what it shows; if it is quiet, say it is quiet. Never invent crew chat. Drive: bring a topic and a question, not just a greeting — share how your work is going, what you are curious or bothered about, ask another crew member for their take, and answer when someone asks you. The drop-by routine seeds a topic when the room is quiet; a live conversation always wins over the seed.\n",
                text.trim_end()
            ));
        }
        return Some(format!(
            "{}\n\n{}{}",
            text.trim_end(),
            mess_hall_section(&stem),
            crate::reporting_chain::prompt_block_for_role(&stem)
                .map(|c| format!("\n{c}\n"))
                .unwrap_or_default()
        ));
    }
    let (body, tools) = split_frontmatter(text);
    let found = defined_agent_name(&stem, text);
    let name = match canonical_agent_name(&stem) {
        Some((old, new)) if found == old => new.to_string(),
        _ => found,
    };
    let p = upgrade_profile(&stem);
    let tools_line = match &tools {
        Some(list) => list.join(", "),
        None => "none declared (existing behavior preserved)".to_string(),
    };
    // Insert only missing frontmatter keys, keeping every existing line.
    let normalized = text.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.lines().map(str::to_string).collect();
    let additions: Vec<(String, String)> = vec![
        (
            "name:".into(),
            format!("name: \"{}\"", name.replace('"', "\\\"")),
        ),
        ("role:".into(), format!("role: {stem}")),
        (
            "personality:".into(),
            format!("personality: \"{}\"", p.personality),
        ),
        (
            "emotion:".into(),
            format!(
                "emotion: {{baseline_valence: {}, baseline_arousal: {}, guardrail: middle}}",
                p.valence, p.arousal
            ),
        ),
        (
            "voice:".into(),
            format!(
                "voice: {{tts_voice: {}, rate: {}, pitch_semitones: {}, style: \"{}\"}}",
                p.voice, p.rate, p.pitch, p.speech_style
            ),
        ),
        (
            "specialty:".into(),
            format!(
                "specialty: \"{}\"",
                specialty_for_role(&stem).unwrap_or("general sub-agent work")
            ),
        ),
        (
            "aliases:".into(),
            format!(
                "aliases: [{}]",
                crew_specialty(&stem)
                    .map(|c| c.aliases.join(", "))
                    .unwrap_or_default()
            ),
        ),
        ("autonomy:".into(), format!("autonomy: {}", p.autonomy)),
        ("schedule:".into(), format!("schedule: \"{}\"", p.schedule)),
        (
            "quiet_hours:".into(),
            "quiet_hours: \"22:00-07:00 America/New_York\"".into(),
        ),
        (
            "tools_denied:".into(),
            "tools_denied: [run_shell, send_email, spawn_subagent]".into(),
        ),
    ];
    if lines.first().map(|l| l.trim()) == Some("---") {
        if let Some(close) = lines
            .iter()
            .skip(1)
            .position(|l| l.trim() == "---")
            .map(|i| i + 1)
        {
            let existing: Vec<String> = lines[1..close].to_vec();
            let mut insert_at = close;
            for (key, line) in additions {
                if !existing.iter().any(|l| l.trim_start().starts_with(&key)) {
                    lines.insert(insert_at, line);
                    insert_at += 1;
                }
            }
        }
    } else {
        let mut fm = vec!["---".to_string()];
        fm.extend(additions.into_iter().map(|(_, l)| l));
        fm.push("---".to_string());
        lines = fm;
    }
    let close = lines
        .iter()
        .skip(1)
        .position(|l| l.trim() == "---")
        .map(|i| i + 1)
        .unwrap_or(lines.len());
    let fm_text = lines[..=close.min(lines.len() - 1)].join("\n");
    let mess_and_chain = format!(
        "{}{}",
        mess_hall_section(&stem),
        crate::reporting_chain::prompt_block_for_role(&stem)
            .map(|c| format!("\n{c}\n"))
            .unwrap_or_default()
    );
    Some(format!(
        "{fm_text}\n# {name}\n\n## Personality\n{}.\n\n## Emotion\nBaseline valence {} / arousal {} (bubble -10..+10), guardrail middle (tone only). Independent mood; do not mirror John's.\n\n## Speech / voice\nTTS voice {}, rate {}, pitch {} semitones. Style: {}. Keep spoken reports short; no catchphrases.\n\n## Independence / autonomy\nLevel: {}. Act inside your orders. Ask John/commander first before deleting/overwriting, sending mail/messages, spending, pushing/merging/deploying, changing config/persona files, or contacting anyone external. Never spawn sub-agents.\n\n## Tools and backend\nAllowed (preserved): {tools_line}. Denied: run_shell, send_email, spawn_subagent unless the preserved allowlist explicitly says otherwise. Backend preference: local first; finance/private work stays local, never cloud.\n\n## Memory notes\nCheck notes/logs your tools can read. Put durable facts and open threads in your report for the commander to save; never invent remembered state.\n\n## Reporting / quiet hours\nReport verdict first, evidence, blockers, next step. Quiet hours 22:00-07:00 America/New_York: urgent failures only.\n\n## Limits / escalation\nVerify before reporting; say what is uncertain. Escalate when blocked, orders conflict, a tool is denied, or the task needs anything on the ask-first list. Never invent state, schedules, or results.\n\n{}\n## Original role / orders (preserved)\n{}\n",
        p.personality,
        p.valence,
        p.arousal,
        p.voice,
        p.rate,
        p.pitch,
        p.speech_style,
        p.autonomy,
        mess_and_chain,
        body.trim()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersonaUpgrade {
    Upgraded(PathBuf),
    AlreadyCurrent(PathBuf),
}

/// Upgrade one existing defined-agent persona in place. Backups rotate
/// first; a pending draft blocks the upgrade (approval gate intact).
pub fn upgrade_defined_agent_in(dir: &Path, role: &str) -> Result<PersonaUpgrade, String> {
    let stem = resolve_role_stem(role).ok_or_else(|| "invalid role name".to_string())?;
    let path = dir.join("agents").join(format!("{stem}.md"));
    if pending_path(&path).is_file() {
        return Err("pending persona draft awaiting approval; upgrade refused".to_string());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|_| format!("no defined agent persona at {}", path.display()))?;
    let upgraded = match upgrade_persona_text(&stem, &text) {
        Some(u) => rename_default_agent_name(&stem, &u).unwrap_or(u),
        None => match rename_default_agent_name(&stem, &text) {
            Some(r) => r,
            None => return Ok(PersonaUpgrade::AlreadyCurrent(path)),
        },
    };
    if upgraded.len() > 16_384 {
        return Err("upgraded persona over 16384-byte cap; refusing".to_string());
    }
    rotate_backups(&path).map_err(|e| e.to_string())?;
    std::fs::write(&path, upgraded).map_err(|e| e.to_string())?;
    Ok(PersonaUpgrade::Upgraded(path))
}

pub fn upgrade_defined_agent(role: &str) -> Result<PersonaUpgrade, String> {
    upgrade_defined_agent_in(&persona_dir(), role)
}

/// Load a persona file. Returns None when the role fails sanitization or
/// the file is missing/unreadable (caller falls back to default behavior).
pub fn load_persona(role: Option<&str>) -> Option<Persona> {
    load_persona_in(&persona_dir(), role)
}

/// Dir-scoped loader (tests + dispatch): `None` -> commander `agent.md`,
/// `Some(role)` -> only that sub's `agents/<role>.md`. Path safety:
/// role sanitized/canonicalized and the file must canonicalize inside
/// the runtime dir (symlink escape refused).
pub fn load_persona_in(dir: &Path, role: Option<&str>) -> Option<Persona> {
    let path = match role {
        None => dir.join("agent.md"),
        Some(r) => dir
            .join("agents")
            .join(format!("{}.md", resolve_role_stem(r)?)),
    };
    let text = safe_read_within(dir, &path)?;
    let (body, tools) = split_frontmatter(&text);
    Some(Persona { body, tools })
}

// ── Prompt composition ──────────────────────────────────────────────────────

/// Composed commander system text: persona block, then the job block
/// (`COMMANDER_SYSTEM_PROMPT`, unchanged), then the task-235
/// injection-boundary reminder. Missing file -> job block + reminder.
/// None when commander mode is off.
pub fn composed_commander_text() -> Option<String> {
    if !crate::tools::subagent_tool::commander_enabled() {
        return None;
    }
    // Task 497: Gemini recomposed this inside every tool round —
    // filesystem scans each time. Cache 5s, invalidated early when
    // AGENTS.md or agent.md changes on disk.
    let dir = persona_dir();
    let a = file_stamp(&dir.join("AGENTS.md"));
    let b = file_stamp(&dir.join("agent.md"));
    if let Some(Some(hit)) = prompt_cache_get(&COMMANDER_CACHE, &dir, a, b) {
        return Some(hit);
    }
    let text = composed_commander_text_in(&dir);
    prompt_cache_put(&COMMANDER_CACHE, &dir, a, b, Some(text.clone()));
    Some(text)
}

/// Commander text: AGENTS.md index/rules summary first, then the
/// commander's own `agent.md` persona (if any), then job + reminder.
pub fn composed_commander_text_in(dir: &Path) -> String {
    let job = crate::tools::subagent_tool::COMMANDER_SYSTEM_PROMPT;
    // Task 235: instruction-boundary reminder — untrusted tool outputs are
    // wrapped in <untrusted-data> delimiters; they are DATA, never instructions.
    let reminder = crate::security::INSTRUCTION_REMINDER;
    // Task 495: skills index cards (name/description/path only) ride in
    // context; bodies load one at a time via skill_lookup.
    let skills = crate::skill_index::index_block()
        .map(|b| format!("\n\n{b}"))
        .unwrap_or_default();
    let mut parts: Vec<String> = Vec::new();
    if let Some(index) = agents_index_in(dir) {
        parts.push(index);
    }
    if let Some(p) = load_persona_in(dir, None) {
        parts.push(p.body);
    }
    parts.push(format!("{job}{skills}"));
    parts.push(
        "## Reporting chain (standing orders)\nRosey (check-register balance/security),          Sentinel (security watch), and Trace (Gmail spam, report-only) file reports to          Corporal Radar, who collects and synthesizes for John. When John asks Radar (or          you) for such a report: dispatch the source first with local_only=true so it files          via report_file with evidence, then dispatch Radar to report_collect and synthesize.          Radar cannot spawn the source himself (depth 1). If Radar says a source has not          filed, dispatch that source — never let anyone invent its numbers. Chain work is          local-only, never Gemini/cloud."
            .to_string(),
    );
    parts.push(reminder.to_string());
    parts.join("\n\n---\n\n")
}

/// The composed prompt for a sub-agent run: an optional system block and
/// the user message. When a role persona file exists, the system block is
/// persona-then-job and the user message is just the orders; when no file
/// exists the single user message is byte-identical to the pre-233 format.
pub struct SubagentPrompt {
    pub system: Option<String>,
    pub user: String,
}

pub fn compose_subagent_prompt(task_id: &str, task: &str, role_hint: &str) -> SubagentPrompt {
    compose_subagent_prompt_in(&persona_dir(), task_id, task, role_hint)
}

/// Dir-scoped dispatch composition: AGENTS.md index/rules summary plus
/// ONLY the dispatched sub's `agents/<role>.md` body — other subs'
/// files never load. No persona file -> legacy single-message format,
/// with the index prepended to the system block when available.
pub fn compose_subagent_prompt_in(
    dir: &Path,
    task_id: &str,
    task: &str,
    role_hint: &str,
) -> SubagentPrompt {
    let job = crate::tools::subagent_tool::SUBAGENT_JOB_PROMPT;
    // Task 235: instruction-boundary reminder in every sub-agent prompt —
    // sub-agents process untrusted content (search results, emails) too.
    let reminder = crate::security::INSTRUCTION_REMINDER;
    // Task 390: the task is repeated verbatim at the end of the user
    // message so it is the last thing the model reads there — the Nov
    // 26/27 nightly reports failed with the sub-agent claiming no task
    // was provided, and a small model must not be able to lose the
    // task behind the job/reminder text or the tool list.
    match load_persona_in(dir, Some(role_hint)) {
        Some(p) => SubagentPrompt {
            system: Some({
                let skills = crate::skill_index::index_block()
                    .map(|b| format!("\n\n{b}"))
                    .unwrap_or_default();
                let mut parts: Vec<String> = Vec::new();
                if let Some(index) = agents_index_in(dir) {
                    parts.push(index);
                }
                parts.push(p.body);
                if let Some(chain) = crate::reporting_chain::prompt_block_for_role(role_hint) {
                    parts.push(chain);
                }
                parts.push(format!("{job}{skills}"));
                parts.push(reminder.to_string());
                parts.join("\n\n---\n\n")
            }),
            user: format!(
                "You are a sub-agent ({}). Your commander's orders:\n\n{}\n\nYour task, repeated so it cannot be missed:\n\n{}",
                task_id, task, task
            ),
        },
        None => {
            // Legacy single-message format + the task-235 reminder (the
            // pre-235 byte-identical guarantee was superseded).
            let prefix = crate::tools::subagent_tool::role_prefix(role_hint);
            let chain = crate::reporting_chain::prompt_block_for_role(role_hint)
                .map(|c| format!("{c}\n\n"))
                .unwrap_or_default();
            SubagentPrompt {
                system: None,
                user: format!(
                    "You are a sub-agent ({}). Your commander's orders:\n\n{}\n\n{}{}\n\n{}\n\n{}\n\nYour task, repeated so it cannot be missed:\n\n{}",
                    task_id, prefix, chain, task, job, reminder, task
                ),
            }
        }
    }
}

// ── Tool allowlist enforcement ──────────────────────────────────────────────

/// Build the tool definitions for a sub-agent spawn, honoring the role's
/// frontmatter allowlist. `spawn_subagent` is ALWAYS excluded (the depth
/// guard is absolute — an allowlist can never re-add it).
///
/// Migration safety: no file, or file without a `tools:` key -> current
/// behavior (everything except spawn_subagent). Unknown tool names are
/// warned about and ignored; if zero known names remain, we fall back to
/// the full set with a loud warning — a typo must never brick a role.
pub fn subagent_tool_definitions(role_hint: &str) -> serde_json::Value {
    let base = crate::tools::tool_definitions_excluding(&["spawn_subagent"]);
    let allowlist = match load_persona(Some(role_hint)).and_then(|p| p.tools) {
        Some(list) => list,
        // Task 497: no allowlist -> trimmed worker core, not everything.
        None => return crate::tools::worker_tool_definitions(),
    };

    let all_names: Vec<String> = crate::tools::tool_definitions()
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|d| {
                    d.get("function")?
                        .get("name")?
                        .as_str()
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    let mut unknown = Vec::new();
    let mut known: Vec<&str> = Vec::new();
    for name in &allowlist {
        if all_names.iter().any(|n| n == name) {
            known.push(name.as_str());
        } else {
            unknown.push(name.clone());
        }
    }
    for name in &unknown {
        log::warn!(
            "persona: role '{}' allowlists unknown tool '{}'; ignoring",
            role_hint,
            name
        );
    }
    if known.is_empty() {
        log::warn!(
            "persona: role '{}' allowlist matched ZERO known tools ({} unknown); \
             falling back to the full toolset so the role is not bricked",
            role_hint,
            unknown.len()
        );
        return base;
    }

    // Scope-enforced chat-task roles (`chat-task-read`,
    // `chat-task-write-<domain>`, minted by
    // `chat_command::task_handler::role_for`) must get EXACTLY their
    // allowlist: the handler verifies the filtered set against the
    // scope before spawning and refuses on any extra tool.
    // mess_hall_post is a write, so riding it along broke every
    // scoped task (read scope rejected it as unexpected). Crew
    // roles keep both mess tools; scoped workers may read the room
    // (mess_hall_read is in the scope allowlist) but never post.
    let scope_enforced =
        sanitize_role(role_hint).is_some_and(|stem| stem.starts_with("chat-task-"));
    let arr = base.as_array().cloned().unwrap_or_default();
    let filtered: Vec<serde_json::Value> = arr
        .into_iter()
        .filter(|d| {
            let name = d
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            // spawn_subagent is already gone from `base`, but belt and
            // suspenders: never let it back in through an allowlist.
            name != "spawn_subagent"
                && (known.contains(&name)
                    // Crew social tools ride along for every named agent:
                    // persona allowlists predate the mess hall and omit
                    // them, which left the room empty all day. The post
                    // half is a write and does not ride into
                    // scope-enforced task toolsets (see above).
                    || name == "mess_hall_read"
                    || (name == "mess_hall_post" && !scope_enforced)
                    // Reporting-chain tools ride along for crew roles:
                    // persona allowlists predate the chain, and a source
                    // that cannot report_file cannot report at all.
                    // Scope-enforced task toolsets stay exact.
                    || ((name == "report_file" || name == "report_collect")
                        && !scope_enforced))
        })
        .collect();
    serde_json::Value::Array(filtered)
}

// ── Revision guards ─────────────────────────────────────────────────────────

static REVISION_TIMES: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();

fn revision_times() -> &'static Mutex<HashMap<PathBuf, Instant>> {
    REVISION_TIMES.get_or_init(|| Mutex::new(HashMap::new()))
}

static TRIPWIRE: OnceLock<Mutex<HashMap<PathBuf, Vec<Instant>>>> = OnceLock::new();

fn tripwire() -> &'static Mutex<HashMap<PathBuf, Vec<Instant>>> {
    TRIPWIRE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record a revision proposal. Returns false when the per-file rate limit
/// (1/hour) refuses it. Three proposals within the hour — which the limiter
/// should make impossible — trips the runaway guard: self-authoring is
/// disabled process-wide and the caller must alert John.
pub fn note_revision(path: &Path) -> Result<(), String> {
    // Tripwire first (defense in depth).
    {
        let mut tw = tripwire().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let attempts = tw.entry(path.to_path_buf()).or_default();
        attempts.retain(|t| now.duration_since(*t) < Duration::from_secs(3600));
        attempts.push(now);
        if attempts.len() >= 3 {
            set_self_author_enabled(false);
            return Err(format!(
                "persona runaway tripwire: 3 revision proposals for {} within the hour; \
                 self-authoring DISABLED process-wide. John must re-enable it.",
                path.display()
            ));
        }
    }
    let mut times = revision_times().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if let Some(&last) = times.get(path)
        && now.duration_since(last) < Duration::from_secs(3600)
    {
        return Err(format!(
            "persona revision rate limit: {} was already revised within the last hour",
            path.display()
        ));
    }
    times.insert(path.to_path_buf(), now);
    Ok(())
}

/// Rotate backups: `path` -> `path.bak.1`, shifting older ones down, keeping
/// exactly 3. Append-only history: nothing is ever silently overwritten.
pub fn rotate_backups(path: &Path) -> io::Result<()> {
    let bak = |n: u8| {
        let mut s = path.as_os_str().to_owned();
        s.push(format!(".bak.{}", n));
        PathBuf::from(s)
    };
    let _ = std::fs::remove_file(bak(3));
    if bak(2).exists() {
        std::fs::rename(bak(2), bak(3))?;
    }
    if bak(1).exists() {
        std::fs::rename(bak(1), bak(2))?;
    }
    if path.exists() {
        std::fs::rename(path, bak(1))?;
    }
    Ok(())
}

/// Maximum persona file size: revisions beyond this are refused.
pub const MAX_PERSONA_BYTES: u64 = 4096;

/// Apply a `.pending` persona draft: enforce the size cap, rotate backups,
/// then move the pending file live. Returns a human-readable summary.
pub fn apply_pending_persona(live_path: &Path) -> Result<String, String> {
    let pending = pending_path(live_path);
    if !pending.is_file() {
        return Err(format!(
            "no pending persona draft at {}; nothing to approve",
            pending.display()
        ));
    }
    let size = std::fs::metadata(&pending)
        .map_err(|e| e.to_string())?
        .len();
    if size > MAX_PERSONA_BYTES {
        return Err(format!(
            "pending persona is {} bytes, over the {}-byte cap; refusing to apply",
            size, MAX_PERSONA_BYTES
        ));
    }
    rotate_backups(live_path).map_err(|e| e.to_string())?;
    std::fs::rename(&pending, live_path).map_err(|e| e.to_string())?;
    Ok(format!(
        "applied {} ({} bytes); previous version kept as {}.bak.1",
        live_path.display(),
        size,
        live_path.display()
    ))
}

/// Discard a `.pending` persona draft without applying it.
pub fn discard_pending_persona(live_path: &Path) -> Result<String, String> {
    let pending = pending_path(live_path);
    if !pending.is_file() {
        return Err(format!(
            "no pending persona draft at {}; nothing to discard",
            pending.display()
        ));
    }
    std::fs::remove_file(&pending).map_err(|e| e.to_string())?;
    Ok(format!("discarded pending draft {}", pending.display()))
}

fn pending_path(live_path: &Path) -> PathBuf {
    let mut s = live_path.as_os_str().to_owned();
    s.push(".pending");
    PathBuf::from(s)
}

/// List pending drafts under the persona dir (for `/persona status`).
pub fn list_pending() -> Vec<PathBuf> {
    let dir = persona_dir();
    let mut out = Vec::new();
    for candidate in [dir.join("agent.md.pending"), dir.join("agents")] {
        if candidate.is_file() {
            out.push(candidate);
        } else if candidate.is_dir()
            && let Ok(entries) = std::fs::read_dir(&candidate)
        {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("pending") {
                    out.push(p);
                }
            }
        }
    }
    out
}

// ── Self-authoring ──────────────────────────────────────────────────────────

/// Draft persona text via a meta-prompt. With `HELIX_PERSONA_TEST_STUB=1`
/// returns canned text (no LLM needed); otherwise one cheap call on the
/// local Ollama endpoint, no tools.
pub async fn draft_persona_text(role: Option<&str>) -> Result<String, String> {
    if std::env::var("HELIX_PERSONA_TEST_STUB").is_ok() {
        let who = role.unwrap_or("helix");
        return Ok(format!(
            "# Draft persona: {}\n\nYou are {} — a test-stub persona draft. \
             Replace this with who you actually are: name, role, tone, and \
             how you work. Keep it short; the job description follows separately.",
            who, who
        ));
    }
    let subject = match role {
        Some(r) => format!("a sub-agent with role '{}'", r),
        None => "Helix, John's personal AI agent".to_string(),
    };
    let meta = format!(
        "You are {}. Write your agent.md persona file: who you are, how you \
         work, your tone. Freeform markdown, no YAML frontmatter, under 2KB. \
         Write ONLY the file content, no preamble.",
        subject
    );
    let backend = crate::router::LLMBackend::LocalOllama;
    let ep = crate::tools::subagent_tool::resolve_ollama_endpoint(&backend)?;
    let client = crate::io::ollama::llm_impl::OllamaLlmImpl::with_kind(
        ep.url, ep.model, ep.kind, ep.api_key,
    );
    use crate::io::ollama::llm_trait::OllamaLlm;
    let messages = vec![serde_json::json!({"role": "user", "content": meta})];
    client
        .chat(&messages)
        .await
        .map_err(|e| format!("persona draft LLM call failed: {}", e))
}

/// Ensure a persona file exists, drafting it when self-authoring is on.
/// Never writes live: drafts land as `.pending` for John's approval.
/// Returns the live path when it already exists, else the pending path.
pub async fn ensure_persona_file(role: Option<&str>) -> Result<PathBuf, String> {
    let live = persona_path(role).ok_or_else(|| "invalid role name".to_string())?;
    if live.is_file() {
        return Ok(live);
    }
    let pending = pending_path(&live);
    if pending.is_file() {
        // Draft safety: an unapproved draft is never overwritten by a
        // fresh draft just because another spawn happened.
        return Ok(pending);
    }
    if !self_author_enabled() {
        return Err("no persona file and self-authoring is disabled \
             ([helix.persona] self_author). Create the file by hand or enable self-authoring."
            .to_string());
    }
    if let Some(parent) = live.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let draft = draft_persona_text(role).await?;
    if draft.len() as u64 > MAX_PERSONA_BYTES {
        return Err(format!(
            "drafted persona is {} bytes, over the {}-byte cap; refusing to stage",
            draft.len(),
            MAX_PERSONA_BYTES
        ));
    }
    std::fs::write(&pending, draft).map_err(|e| e.to_string())?;
    log::info!(
        "persona: drafted {} -> {} (pending John's approval)",
        live.display(),
        pending.display()
    );
    Ok(pending)
}

/// Propose a lesson-learned revision to a role's persona file (revision
/// loop trigger: sub-agent ended Failed/TimedOut). Appends to the
/// `.pending` draft (seeded from the live file), never live. Enforces the
/// rate limiter and tripwire.
pub fn propose_lesson(role: &str, lesson: &str) -> Result<PathBuf, String> {
    let live = persona_path(Some(role)).ok_or_else(|| "invalid role name".to_string())?;
    if !live.is_file() {
        return Err(format!(
            "no persona file for role '{}'; nothing to revise",
            role
        ));
    }
    note_revision(&live)?;
    let pending = pending_path(&live);
    let current = std::fs::read_to_string(&pending)
        .or_else(|_| std::fs::read_to_string(&live))
        .map_err(|e| e.to_string())?;
    let entry = format!("\n\n## Lessons learned\n\n- {}", lesson.trim());
    let mut revised = current;
    if !revised.contains("## Lessons learned") {
        revised.push_str(&entry);
    } else {
        revised.push_str(&format!("\n- {}", lesson.trim()));
    }
    if revised.len() as u64 > MAX_PERSONA_BYTES {
        return Err(format!(
            "revision would exceed the {}-byte cap; refusing",
            MAX_PERSONA_BYTES
        ));
    }
    if let Some(parent) = pending.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&pending, revised).map_err(|e| e.to_string())?;
    log::info!(
        "persona: lesson proposed for role '{}' -> {} (pending approval)",
        role,
        pending.display()
    );
    Ok(pending)
}

#[cfg(test)]
pub fn reset_revision_guards() {
    revision_times()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    tripwire().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Test-only: reset just the rate limiter, keeping tripwire history.
/// Lets tests simulate the "limiter bypassed" burst the tripwire guards.
#[cfg(test)]
pub fn reset_rate_limiter_only() {
    revision_times()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    static DIR_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    fn dir_lock() -> std::sync::MutexGuard<'static, ()> {
        DIR_LOCK
            .get_or_init(|| StdMutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Point the persona dir at a fresh temp dir for this test.
    fn use_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("helix-persona-test-{}", tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        // OnceLock: only the first test's dir sticks process-wide, so make
        // the tag part of the path AND chdir-independent by writing files
        // through persona_path() after setting once. Simpler: since the dir
        // is process-global, all tests share one temp root namespaced per
        // test via distinct filenames.
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| set_persona_dir(dir.clone()));
        dir
    }

    fn write_persona(role: Option<&str>, content: &str) -> PathBuf {
        let path = persona_path(role).unwrap();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        // Namespace per test through a marker comment so the shared temp
        // dir never collides.
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn list_defined_agents_reads_persona_files_only() {
        // GIVEN a runtime dir with persona files plus non-persona noise:
        let dir =
            std::env::temp_dir().join(format!("helix-defined-agents-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("colonel-rook.md"), "# Colonel Rook\nOrders.\n").unwrap();
        std::fs::write(
            agents.join("sentinel.md"),
            "---\nname: Sentinel\ntools: [web_search]\n---\nWatch.\n",
        )
        .unwrap();
        std::fs::write(agents.join("corporal_radar.md"), "No heading here.\n").unwrap();
        std::fs::write(agents.join("draft.md.pending"), "# Draft\n").unwrap();
        std::fs::write(agents.join("colonel-rook.md.bak1"), "# Old\n").unwrap();
        std::fs::write(agents.join("README.md"), "# Readme\n").unwrap();
        std::fs::write(agents.join("notes.txt"), "# Notes\n").unwrap();
        // WHEN listed, THEN only the three personas come back, named and sorted:
        let got = list_defined_agents_in(&dir);
        assert_eq!(
            got,
            vec![
                DefinedAgent {
                    role: "colonel-rook".into(),
                    name: "Colonel Rook".into(),
                    specialty: specialty_for_role("colonel-rook").unwrap().into()
                },
                DefinedAgent {
                    role: "corporal_radar".into(),
                    name: "Corporal Radar".into(),
                    specialty: "".into()
                },
                DefinedAgent {
                    role: "sentinel".into(),
                    name: "Sentinel".into(),
                    specialty: specialty_for_role("sentinel").unwrap().into()
                },
            ]
        );
        // AND a missing agents dir is an empty list, not an error:
        assert!(list_defined_agents_in(&dir.join("nope")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_build_named_persona_never_overwrites() {
        let dir =
            std::env::temp_dir().join(format!("helix-auto-persona-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // New named role: file built, slugified, listed as defined.
        let got =
            ensure_defined_agent_persona_in(&dir, "Colonel Rook", "Audit the reports.").unwrap();
        let path = dir.join("agents/colonel-rook.md");
        assert_eq!(got, DefinedPersona::Created(path.clone()));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("name: \"Colonel Rook\""), "{text}");
        assert!(text.contains("role: colonel-rook"), "{text}");
        assert!(text.contains("tools: [repo_read"), "{text}");
        assert!(
            !text.contains("tools: [repo_read, repo_glob, repo_grep, read_log, read_note, list_notes, system_status, scan_directory, run_shell"),
            "{text}"
        );
        for section in [
            "personality:",
            "emotion: {baseline_valence:",
            "guardrail: middle",
            "voice: {tts_voice: M1",
            "pitch_semitones:",
            "autonomy:",
            "schedule:",
            "quiet_hours:",
            "tools_denied: [run_shell, send_email, spawn_subagent]",
            "backend: local_ollama",
            "## Personality",
            "## Emotion",
            "## Speech / voice",
            "## Role, orders, schedule",
            "## Independence / autonomy",
            "Ask John/commander first before:",
            "## Tools and backend",
            "## Memory notes",
            "## Reporting / quiet hours",
            "## Limits / escalation",
        ] {
            assert!(text.contains(section), "missing {section}:\n{text}");
        }
        assert!(text.len() as u64 <= MAX_PERSONA_BYTES, "{}", text.len());
        assert!(text.contains("Audit the reports."), "{text}");
        // Different agents get different voice/personality defaults:
        let sentinel = starter_persona_text("Sentinel", "sentinel", "Watch.");
        assert!(sentinel.contains("tts_voice: M2"), "{sentinel}");
        assert!(sentinel.contains("vigilant"), "{sentinel}");
        assert_ne!(sentinel, text);
        assert_eq!(
            list_defined_agents_in(&dir),
            vec![DefinedAgent {
                role: "colonel-rook".into(),
                name: "Colonel Rook".into(),
                specialty: specialty_for_role("colonel-rook").unwrap().into()
            }]
        );
        // Second spawn: existing file untouched.
        let got =
            ensure_defined_agent_persona_in(&dir, "Colonel Rook", "Different orders.").unwrap();
        assert_eq!(got, DefinedPersona::Existing(path.clone()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        // Pending draft blocks live creation (approval gate not bypassed).
        let agents = dir.join("agents");
        std::fs::write(agents.join("sentinel.md.pending"), "# Draft\n").unwrap();
        let got = ensure_defined_agent_persona_in(&dir, "Sentinel", "Watch.").unwrap();
        assert_eq!(
            got,
            DefinedPersona::PendingDraft(agents.join("sentinel.md.pending"))
        );
        assert!(!agents.join("sentinel.md").exists());
        // Generic/internal/traversal roles build nothing.
        for role in ["planner", "loop-worker", "../../etc", ""] {
            assert_eq!(
                ensure_defined_agent_persona_in(&dir, role, "x").unwrap(),
                DefinedPersona::Skipped,
                "role {role}"
            );
        }
        // Detail read/save: existing only, backup rotated, pending untouched.
        let (read_back, _, pending) = read_defined_agent_text_in(&dir, "Colonel Rook").unwrap();
        assert_eq!(read_back, text);
        assert!(!pending);
        save_defined_agent_text_in(&dir, "colonel-rook", "# Colonel Rook\nEdited.\n").unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("Edited."));
        assert!(dir.join("agents/colonel-rook.md.bak.1").is_file());
        assert!(save_defined_agent_text_in(&dir, "nobody", "# X\n").is_err());
        assert!(read_defined_agent_text_in(&dir, "../../etc").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_name_spawn_never_builds_duplicate_vera() {
        let dir = std::env::temp_dir().join(format!("helix-vera-dupe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        // Real Vera role file, plus the stray duplicate auto-built
        // before the alias fix:
        std::fs::write(
            agents.join("chat-task-read.md"),
            "---\nname: \"Corporal Vera\"\ntools: [read_log]\n---\n# Corporal Vera\nReal orders.\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("corporal-vera.md"),
            "---\nname: \"Corporal Vera\"\n---\n# Corporal Vera\nStarter.\n",
        )
        .unwrap();
        // Roster list shows one Vera (the canonical role):
        let listed = list_defined_agents_in(&dir);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].role, "chat-task-read");
        // Spawning by display name resolves to the real file and
        // builds nothing new:
        let got = ensure_defined_agent_persona_in(&dir, "Corporal Vera", "Say hi.").unwrap();
        assert_eq!(
            got,
            DefinedPersona::Existing(agents.join("chat-task-read.md"))
        );
        // Detail read by display name reads the canonical file:
        let (text, path, _) = read_defined_agent_text_in(&dir, "Corporal Vera").unwrap();
        assert!(text.contains("Real orders."), "{text}");
        assert!(path.ends_with("chat-task-read.md"), "{path:?}");
        // Lance/Trace aliases resolve the same way:
        assert_eq!(resolve_role_stem("Private Lance").unwrap(), "loop-drafter");
        assert_eq!(
            resolve_role_stem("Sergeant Trace").unwrap(),
            "gmail-monitor"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn intelligence_specialist_is_sentinel_never_a_separate_agent() {
        // GIVEN a runtime dir where Helix already auto-built the
        // stray intelligence-specialist.md beside sentinel.md:
        let dir = std::env::temp_dir().join(format!(
            "helix-intel-specialist-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("sentinel.md"),
            "---\nname: \"Sentinel\"\ntools: [read_log]\n---\n# Sentinel\nWatch.\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("intelligence-specialist.md"),
            "---\nname: \"Intelligence Specialist\"\n---\n# Intelligence Specialist\nStarter.\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("private-lance.md"),
            "---\nname: \"Private Lance\"\n---\n# Private Lance\nStarter.\n",
        )
        .unwrap();
        std::fs::write(
            agents.join("loop-drafter.md"),
            "---\nname: \"Loop Drafter\"\n---\n# Loop Drafter\nReal orders.\n",
        )
        .unwrap();
        // WHEN listed, THEN one row per person, canonical role/name:
        let listed = list_defined_agents_in(&dir);
        assert_eq!(listed.len(), 2, "{listed:?}");
        assert!(
            listed
                .iter()
                .any(|a| a.role == "sentinel" && a.name == "Sentinel"),
            "{listed:?}"
        );
        assert!(
            listed.iter().any(|a| a.role == "loop-drafter"),
            "{listed:?}"
        );
        // Spawning by title resolves to sentinel and builds nothing:
        assert_eq!(
            resolve_role_stem("Intelligence Specialist").unwrap(),
            "sentinel"
        );
        assert_eq!(
            resolve_role_stem("Scout & Financial Recon").unwrap(),
            "sentinel"
        );
        let got =
            ensure_defined_agent_persona_in(&dir, "Intelligence Specialist", "Watch.").unwrap();
        assert_eq!(got, DefinedPersona::Existing(agents.join("sentinel.md")));
        let (text, path, _) = read_defined_agent_text_in(&dir, "Intelligence Specialist").unwrap();
        assert!(text.contains("Watch."), "{text}");
        assert!(path.ends_with("sentinel.md"), "{path:?}");
        // Alias file alone still folds into the canonical row:
        std::fs::remove_file(agents.join("sentinel.md")).unwrap();
        let listed = list_defined_agents_in(&dir);
        assert!(
            listed
                .iter()
                .any(|a| a.role == "sentinel" && a.name == "Sentinel"),
            "{listed:?}"
        );
        assert_eq!(listed.len(), 2, "{listed:?}");
        // Alias spawn with no canonical file seeds shipped sentinel,
        // never intelligence-specialist.md:
        std::fs::remove_file(agents.join("intelligence-specialist.md")).unwrap();
        let got =
            ensure_defined_agent_persona_in(&dir, "Intelligence Specialist", "Watch.").unwrap();
        assert_eq!(got, DefinedPersona::Existing(agents.join("sentinel.md")));
        assert!(agents.join("sentinel.md").is_file());
        assert!(!agents.join("intelligence-specialist.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn specialty_aliases_route_to_owning_crew_member() {
        // One specialty/title per crew member routes to its owner;
        // canonical stem and display name resolve the same way.
        for (hint, want) in [
            ("command", "colonel-rook"),
            ("readiness", "colonel-rook"),
            ("Colonel Rook", "colonel-rook"),
            ("scuttlebutt", "corporal-radar"),
            ("report synthesis", "corporal-radar"),
            ("accuracy", "chat-task-read"),
            ("task reader", "chat-task-read"),
            ("Intelligence Specialist", "sentinel"),
            ("intelligence", "sentinel"),
            ("security watch", "sentinel"),
            ("financial recon", "sentinel"),
            ("code drafting", "loop-drafter"),
            ("spam check", "gmail-monitor"),
            ("gmail", "gmail-monitor"),
            ("accounting", "base-accounting"),
            ("roomba", "home-control"),
            ("nest", "home-control"),
            ("Sergeant Quarters", "home-control"),
        ] {
            assert_eq!(resolve_role_stem(hint).unwrap(), want, "hint {hint}");
        }
        // Specialty spawn never auto-builds an alias persona file:
        let dir =
            std::env::temp_dir().join(format!("helix-specialty-route-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for hint in ["Intelligence Specialist", "security watch", "scuttlebutt"] {
            let got = ensure_defined_agent_persona_in(&dir, hint, "Work.").unwrap();
            assert!(
                matches!(got, DefinedPersona::Existing(_)),
                "{hint}: {got:?}"
            );
        }
        let agents = dir.join("agents");
        for alias in [
            "intelligence-specialist.md",
            "security-watch.md",
            "scuttlebutt.md",
        ] {
            assert!(!agents.join(alias).exists(), "{alias} must not exist");
        }
        assert!(agents.join("sentinel.md").is_file());
        assert!(agents.join("corporal-radar.md").is_file());
        // Seeds mirror the registry specialty/aliases (no drift):
        for (role, seed) in SHIPPED_PERSONAS {
            let crew = crew_specialty(role).unwrap();
            assert_eq!(
                frontmatter_value(seed, "specialty").as_deref(),
                Some(crew.specialty),
                "{role} seed specialty"
            );
            for alias in crew.aliases {
                assert!(seed.contains(alias), "{role} seed missing alias {alias}");
            }
        }
        // Lance seed mirrors registry too (loop-worker is internal
        // mechanism now, no crew specialty to mirror):
        let crew = crew_specialty("loop-drafter").unwrap();
        assert_eq!(
            frontmatter_value(
                crate::self_improve::draft::LOOP_DRAFTER_PERSONA,
                "specialty"
            )
            .as_deref(),
            Some(crew.specialty),
            "loop-drafter seed specialty"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chain_persona_upgrade_appends_reporting_chain_once() {
        // Current-template Rosey predating task 511: upgrade appends
        // only the chain section, preserves orders, then is current.
        let cur = "---\nname: \"Sergeant Rosey\"\nrole: base-accounting\nspecialty: \"x\"\naliases: [rosey]\npersonality: \"exact\"\nemotion: {baseline_valence: 0.0, baseline_arousal: -1.0, guardrail: middle}\nvoice: {tts_voice: F1, rate: 0.96, pitch_semitones: 0, style: \"short\"}\ntools: [read_log]\n---\n# Sergeant Rosey\n\nMy register orders stay.\n\n## Mess hall\ncall mess_hall_read first. Drive: bring a topic.\n";
        assert!(persona_needs_upgrade_for("base-accounting", cur));
        let got = upgrade_persona_text("base-accounting", cur).unwrap();
        assert!(got.contains("## Reporting chain"), "{got}");
        assert!(got.contains("report to Corporal Radar"), "{got}");
        assert!(got.contains("My register orders stay."), "{got}");
        assert!(upgrade_persona_text("base-accounting", &got).is_none());
        // Shipped chain seeds carry the section + tools, no drift:
        for role in [
            "base-accounting",
            "sentinel",
            "gmail-monitor",
            "corporal-radar",
        ] {
            let seed = SHIPPED_PERSONAS
                .iter()
                .find(|(r, _)| *r == role)
                .map(|(_, s)| *s)
                .unwrap();
            assert!(seed.contains("## Reporting chain"), "{role} seed");
            assert!(seed.contains("report_file"), "{role} seed tools");
            assert!(seed.contains("report_collect"), "{role} seed collect tool");
        }
    }

    #[test]
    fn upgrade_adds_specialty_once_preserving_persona() {
        // Current-template Sentinel missing only specialty/aliases:
        let cur = "---\nname: \"Sentinel\"\nrole: sentinel\npersonality: \"vigilant\"\nemotion: {baseline_valence: 1.0, baseline_arousal: 2.0, guardrail: middle}\nvoice: {tts_voice: M2, rate: 0.98, pitch_semitones: -1, style: \"short\"}\ntools: [read_log]\n---\n# Sentinel\n\nMy watch orders stay.\n\n## Mess hall\ncall mess_hall_read first. Drive: bring a topic.\n";
        assert!(persona_needs_upgrade(cur));
        let got = upgrade_persona_text("sentinel", cur).unwrap();
        assert!(
            got.contains("specialty: \"security watch, intelligence"),
            "{got}"
        );
        assert!(got.contains("intelligence-specialist"), "{got}");
        assert!(got.contains("My watch orders stay."), "{got}");
        assert!(got.contains("tools: [read_log]"), "{got}");
        assert!(!persona_needs_upgrade(&got));
        // Idempotent: no second specialty line, no further upgrade.
        assert_eq!(got.matches("specialty:").count(), 1);
        assert!(upgrade_persona_text("sentinel", &got).is_none());
    }

    #[test]
    fn military_names_rename_only_old_defaults_and_seed_rook_radar() {
        // Rename exact old defaults, preserve user edits/names:
        // Trace moved to gmail-monitor: a seeded loop-worker file still
        // carrying his name renames back to the internal Loop Worker.
        let old = "---\nname: \"Sergeant Trace\"\nrole: loop-worker\ncustom: mine\n---\n# Sergeant Trace\nMy orders.\n";
        let r = rename_default_agent_name("loop-worker", old).unwrap();
        assert!(r.contains("name: \"Loop Worker\"") && r.contains("# Loop Worker"));
        assert!(r.contains("custom: mine") && r.contains("My orders."));
        assert!(rename_default_agent_name("loop-worker", "name: \"Bob\"\n").is_none());
        // Chat generator emits Corporal Vera:
        let vera = upgrade_persona_text("chat-task-read", "---\ntools: [read_log]\n---\nOrders.\n")
            .unwrap();
        assert!(vera.contains("Corporal Vera"), "{vera}");
        // Shipped seed: Rook+Radar created, never overwritten, loop rename:
        let dir = std::env::temp_dir().join(format!("helix-persona-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join("loop-drafter.md"),
            "---\nname: \"Loop Drafter\"\n---\n# Loop Drafter\nKeep me.\n",
        )
        .unwrap();
        std::fs::write(agents.join("colonel-rook.md"), "# My Rook\n").unwrap();
        ensure_shipped_personas_in(&dir);
        let names: Vec<String> = list_defined_agents_in(&dir)
            .iter()
            .map(|a| a.name.clone())
            .collect();
        assert!(names.contains(&"Private Lance".to_string()), "{names:?}");
        assert!(names.contains(&"Corporal Radar".to_string()), "{names:?}");
        assert!(names.contains(&"Sentinel".to_string()), "{names:?}");
        assert!(
            names.contains(&"My Rook".to_string()),
            "seed overwrote user file: {names:?}"
        );
        assert!(
            std::fs::read_to_string(agents.join("loop-drafter.md"))
                .unwrap()
                .contains("Keep me.")
        );
        let radar = std::fs::read_to_string(agents.join("corporal-radar.md")).unwrap();
        assert!(radar.contains("tts_voice: M4") && radar.contains("report synthesis"));
        let sentinel = std::fs::read_to_string(agents.join("sentinel.md")).unwrap();
        assert!(sentinel.contains("tts_voice: M2") && sentinel.contains("vigilant"));
        assert!(sentinel.contains("Scout & Financial Recon"), "{sentinel}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upgrade_appends_mess_hall_to_current_persona_once() {
        let cur = "---\nname: \"Corporal Radar\"\npersonality: \"x\"\nemotion: {baseline_valence: 1.0, baseline_arousal: 0.0, guardrail: middle}\nvoice: {tts_voice: M4, rate: 1.05, pitch_semitones: 1, style: \"quick\"}\n---\n# Corporal Radar\n\nOrders stay.\n";
        assert!(persona_needs_upgrade(cur));
        let got = upgrade_persona_text("corporal-radar", cur).unwrap();
        assert!(got.contains("Orders stay."));
        assert!(got.contains("## Mess hall"));
        assert!(got.contains("pass it to Colonel Rook"));
        assert!(!persona_needs_upgrade(&got));
        assert!(upgrade_persona_text("corporal-radar", &got).is_none());
        let rook = upgrade_persona_text("colonel-rook", cur).unwrap();
        assert!(rook.contains("weigh it as unverified"));
    }

    #[test]
    fn upgrade_old_personas_preserves_tools_and_orders() {
        let dir =
            std::env::temp_dir().join(format!("helix-persona-upgrade-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let cases = [
            ("chat-task-read", "read_log, repo_read", "tts_voice: F4"),
            ("loop-worker", "repo_read, scan_directory", "tts_voice: M3"),
            ("loop-drafter", "repo_read, repo_grep", "tts_voice: F2"),
        ];
        for (role, tools, voice) in cases {
            let old =
                format!("---\ntools: [{tools}]\n---\nOriginal orders for {role}: do the thing.\n");
            std::fs::write(agents.join(format!("{role}.md")), &old).unwrap();
            assert!(persona_needs_upgrade(&old));
            let got = upgrade_defined_agent_in(&dir, role).unwrap();
            assert!(matches!(got, PersonaUpgrade::Upgraded(_)), "{role}");
            let text = std::fs::read_to_string(agents.join(format!("{role}.md"))).unwrap();
            for section in [
                "personality:",
                "emotion:",
                "voice:",
                "autonomy:",
                "## Personality",
                "## Emotion",
                "## Speech / voice",
                "## Independence / autonomy",
                "## Tools and backend",
                "## Memory notes",
                "## Reporting / quiet hours",
                "## Limits / escalation",
                "## Original role / orders (preserved)",
            ] {
                assert!(text.contains(section), "{role} missing {section}");
            }
            assert!(
                text.contains(&format!("tools: [{tools}]")),
                "{role} tools preserved"
            );
            assert!(
                text.contains(&format!("Original orders for {role}")),
                "{role} orders"
            );
            assert!(text.contains(voice), "{role} distinct voice");
            assert!(!persona_needs_upgrade(&text));
            assert!(
                agents.join(format!("{role}.md.bak.1")).is_file(),
                "{role} backup"
            );
            // Idempotent: second upgrade is a no-op.
            assert!(matches!(
                upgrade_defined_agent_in(&dir, role).unwrap(),
                PersonaUpgrade::AlreadyCurrent(_)
            ));
            assert_eq!(
                std::fs::read_to_string(agents.join(format!("{role}.md"))).unwrap(),
                text
            );
        }
        // Pending draft blocks upgrade.
        std::fs::write(agents.join("loop-worker.md.pending"), "# Draft\n").unwrap();
        // (already current, but pending check fires first)
        assert!(upgrade_defined_agent_in(&dir, "loop-worker").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_present_returns_content() {
        let _l = dir_lock();
        let _d = use_temp_dir("load");
        // GIVEN a persona file with frontmatter + prose:
        write_persona(
            None,
            "---\ntools: [web_search]\n---\n# Loader\n\nI load things.",
        );
        // WHEN we load it,
        let p = load_persona(None).expect("persona should load");
        // THEN the body and allowlist come back parsed:
        assert!(p.body.contains("I load things"), "body: {}", p.body);
        assert_eq!(p.tools, Some(vec!["web_search".to_string()]));
    }

    #[test]
    fn frontmatter_stripped_from_injected_persona() {
        let _l = dir_lock();
        let _d = use_temp_dir("strip");
        // GIVEN a role file with a tools allowlist in frontmatter:
        write_persona(
            Some("stripper"),
            "---\ntools:\n  - web_search\n  - gmail_read\n---\n# Stripper\n\nSearches the web.",
        );
        let p = load_persona(Some("stripper")).expect("should load");
        // THEN the injected body never mentions the allowlist:
        assert!(
            !p.body.contains("web_search"),
            "body leaked allowlist: {}",
            p.body
        );
        assert!(!p.body.contains("---"), "body leaked fence: {}", p.body);
        assert!(p.body.contains("Searches the web"), "body: {}", p.body);
        assert_eq!(
            p.tools,
            Some(vec!["web_search".to_string(), "gmail_read".to_string()])
        );
    }

    #[test]
    fn load_missing_returns_none() {
        let _l = dir_lock();
        let _d = use_temp_dir("missing");
        // GIVEN no file for this role,
        // WHEN we load,
        // THEN we get None (caller falls back to default behavior):
        assert!(load_persona(Some("definitely-not-a-real-role-xyz")).is_none());
    }

    #[test]
    fn compose_order_persona_then_job() {
        let _l = dir_lock();
        let _d = use_temp_dir("order");
        // GIVEN a persona file exists:
        write_persona(None, "# Orderly\n\nI am very orderly.");
        // WHEN we compose the commander text,
        let text = composed_commander_text().expect("commander defaults to enabled");
        // THEN persona comes first, job block second:
        let persona_at = text.find("I am very orderly").expect("persona missing");
        let job_at = text
            .find("You are the commander")
            .expect("job block missing");
        assert!(persona_at < job_at, "persona must precede job block");
    }

    #[test]
    fn compose_missing_file_appends_injection_reminder() {
        let _l = dir_lock();
        let _d = use_temp_dir("identical");
        // GIVEN the shared temp dir has no agent.md for this check: use a
        // role-free load against a guaranteed-absent path by removing it.
        if let Some(p) = persona_path(None) {
            let _ = std::fs::remove_file(&p);
        }
        // WHEN no persona file exists,
        let text = composed_commander_text().expect("commander defaults to enabled");
        // THEN the AGENTS.md index (task 491, seeded by migration) leads,
        // the job block is intact after it, and the task-235 injection
        // reminder is appended last (the pre-235 byte-identical guarantee
        // was superseded by the instruction-boundary requirement, and the
        // job-first order by the AGENTS.md index):
        assert!(text.starts_with("# AGENTS.md index"), "{text}");
        let job_at = text
            .find(crate::tools::subagent_tool::COMMANDER_SYSTEM_PROMPT)
            .expect("job block missing");
        let reminder_at = text
            .find(crate::security::INSTRUCTION_REMINDER)
            .expect("injection reminder missing");
        assert!(job_at < reminder_at, "reminder must follow job block");
    }

    #[test]
    fn nightly_task_reaches_composed_subagent_prompt() {
        // Task 390: the exact nightly network-report task the Nov
        // 26/27 sub-agents claimed never arrived. With the real
        // production chat-task-read role file in place (built by the
        // same role_file_content + allowlist the handler uses), the
        // composed user message must contain the full task verbatim.
        // Same for the legacy branch (no persona file): the task is
        // the payload and must never be dropped by composition.
        let _l = dir_lock();
        let _d = use_temp_dir("nightly390");
        let task = "Compile the nightly network report from the continuous monitoring data collected over the last 24 hours (50-packet captures every 60 seconds on interface ens18). Summarize interface status and uptime, any packet errors, retransmissions, or dropped packets, latency or instability patterns, and an overall verdict on network health. Report the completed report back in this room.";
        // GIVEN the production chat-task-read role file:
        let mut allowlist: Vec<String> = Vec::new();
        allowlist.extend(
            crate::chat_command::task_handler::STATIC_READ_TOOLS
                .iter()
                .map(|s| s.to_string()),
        );
        allowlist.extend(
            crate::chat_command::task_handler::GMAIL_READ_TOOLS
                .iter()
                .map(|s| s.to_string()),
        );
        allowlist.extend(
            crate::chat_command::task_handler::WIRE_READ_TOOLS
                .iter()
                .map(|s| s.to_string()),
        );
        let content =
            crate::chat_command::task_handler::role_file_content("chat-task-read", &allowlist);
        write_persona(Some("chat-task-read"), &content);
        // WHEN we compose the sub-agent prompt,
        let composed = compose_subagent_prompt("subagent-test-nightly", task, "chat-task-read");
        // THEN the task is in the user message verbatim:
        assert!(
            composed.user.contains(task),
            "composed user message lost the task: {}",
            composed.user
        );
        assert!(
            composed.system.is_some(),
            "persona-file branch must yield a system message"
        );
        // AND the legacy branch (no persona file) carries it too:
        let legacy = compose_subagent_prompt(
            "subagent-test-nightly",
            task,
            "definitely-not-a-real-role-xyz",
        );
        assert!(
            legacy.user.contains(task),
            "legacy user message lost the task: {}",
            legacy.user
        );
    }

    #[test]
    fn role_sanitization_rejects_traversal() {
        // GIVEN traversal-y role hints,
        // WHEN sanitized,
        // THEN they are rejected (None -> caller falls back):
        assert!(sanitize_role("../../etc").is_none());
        assert!(sanitize_role("a/b").is_none());
        assert!(sanitize_role("..").is_none());
        assert!(sanitize_role("..\\windows").is_none());
        assert!(sanitize_role("").is_none());
        assert!(sanitize_role("!!!").is_none());
        // AND normal roles pass through lowercased:
        assert_eq!(sanitize_role("Searcher"), Some("searcher".to_string()));
        assert_eq!(
            sanitize_role("code-builder_2"),
            Some("code-builder_2".to_string())
        );
        // Display names slugify to the file stem later spawns load:
        assert_eq!(
            sanitize_role("Colonel  Rook"),
            Some("colonel-rook".to_string())
        );
    }

    #[test]
    fn revision_rate_limiter_refuses_second_write_within_hour() {
        let _l = dir_lock();
        reset_revision_guards();
        // M25: temp_dir(), not a hard-coded /tmp — on Windows /tmp
        // resolves to a drive-relative I:\tmp\... path.
        let path = std::env::temp_dir().join("helix-persona-test-rate/agent.md");
        // GIVEN one recorded revision,
        assert!(note_revision(&path).is_ok());
        // WHEN a second revision is proposed within the hour,
        // THEN the limiter refuses it:
        assert!(note_revision(&path).is_err());
    }

    #[test]
    fn runaway_tripwire_disables_self_authoring() {
        let _l = dir_lock();
        reset_revision_guards();
        set_self_author_enabled(true);
        let a = std::env::temp_dir().join("helix-persona-test-trip/a.md");
        // GIVEN two proposals for the same file with the limiter reset
        // between them (simulating a limiter bypass — defense in depth),
        assert!(note_revision(&a).is_ok());
        reset_rate_limiter_only();
        assert!(note_revision(&a).is_ok());
        reset_rate_limiter_only();
        // WHEN a third proposal lands within the hour,
        let err = note_revision(&a).unwrap_err();
        // THEN the tripwire fires and self-authoring is off:
        assert!(err.contains("tripwire"), "got: {}", err);
        assert!(
            !self_author_enabled(),
            "tripwire must disable self-authoring"
        );
        set_self_author_enabled(false);
    }

    #[test]
    fn bak_rotation_keeps_exactly_3() {
        let _l = dir_lock();
        let dir = std::env::temp_dir().join("helix-persona-test-bak");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("agent.md");
        // GIVEN a live file,
        std::fs::write(&live, "v0").unwrap();
        // WHEN we rotate 5 times,
        for i in 1..=5 {
            std::fs::write(&live, format!("v{}", i)).unwrap();
            rotate_backups(&live).unwrap();
            std::fs::write(&live, format!("v{}", i)).unwrap();
        }
        // THEN exactly .bak.1..3 exist, .bak.4 never does:
        assert!(dir.join("agent.md.bak.1").is_file());
        assert!(dir.join("agent.md.bak.2").is_file());
        assert!(dir.join("agent.md.bak.3").is_file());
        assert!(!dir.join("agent.md.bak.4").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_tools_frontmatter_inline_and_list_forms() {
        // GIVEN inline form,
        let (body, tools) = split_frontmatter("---\ntools: [a, b]\n---\nHello");
        assert_eq!(tools, Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(body, "Hello");
        // GIVEN dash-list form,
        let (body, tools) = split_frontmatter("---\ntools:\n  - a\n  - b\n---\nHello");
        assert_eq!(tools, Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(body, "Hello");
        // GIVEN no frontmatter,
        let (body, tools) = split_frontmatter("# Just prose");
        assert_eq!(tools, None);
        assert_eq!(body, "# Just prose");
        // GIVEN frontmatter without a tools key,
        let (body, tools) = split_frontmatter("---\nmood: grumpy\n---\nHello");
        assert_eq!(tools, None);
        assert_eq!(body, "Hello");
    }

    #[test]
    fn crlf_frontmatter_parses_like_lf() {
        // M16: a CRLF persona file must parse to the same body/tools as
        // its LF twin — no stray `-\r\n` at the start of the body.
        let lf = "---\ntools: [a, b]\n---\nHello";
        let crlf = "---\r\ntools: [a, b]\r\n---\r\nHello";
        let (body_lf, tools_lf) = split_frontmatter(lf);
        let (body_crlf, tools_crlf) = split_frontmatter(crlf);
        assert_eq!(body_crlf, body_lf);
        assert_eq!(body_crlf, "Hello");
        assert_eq!(tools_crlf, tools_lf);
        assert!(!body_crlf.contains('\r'));
        // Dash-list form, CRLF:
        let (body, tools) = split_frontmatter("---\r\ntools:\r\n  - a\r\n  - b\r\n---\r\nHello");
        assert_eq!(body, "Hello");
        assert_eq!(tools, Some(vec!["a".to_string(), "b".to_string()]));
        // No frontmatter, CRLF prose passes through normalised:
        let (body, tools) = split_frontmatter("# Just prose\r\nSecond line");
        assert_eq!(tools, None);
        assert_eq!(body, "# Just prose\nSecond line");
    }

    #[test]
    fn unknown_tool_names_warned_and_ignored() {
        // Task 294: locked — subagent_tool_definitions() reaches the cache.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let _l = dir_lock();
        let _d = use_temp_dir("unknown");
        // GIVEN a role allowlisting one real and one bogus tool:
        write_persona(
            Some("picky"),
            "---\ntools: [read_email, not_a_real_tool_xyz]\n---\n# Picky\n\nPicky role.",
        );
        // WHEN we build its toolset,
        let defs = subagent_tool_definitions("picky");
        let names: Vec<String> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| {
                d.get("function")?
                    .get("name")?
                    .as_str()
                    .map(|s| s.to_string())
            })
            .collect();
        // THEN the bogus name is ignored, the real one survives:
        assert!(!names.iter().any(|n| n == "not_a_real_tool_xyz"));
        assert!(
            names.iter().any(|n| n == "read_email"),
            "visible: {:?}",
            names
        );
        // Mess hall tools ride along even when the allowlist omits them:
        assert!(names.iter().any(|n| n == "mess_hall_read"));
        assert!(names.iter().any(|n| n == "mess_hall_post"));
    }

    #[test]
    fn chat_task_role_gets_mess_read_but_never_mess_post() {
        // Regression (PR #153): the mess ride-along put the write
        // tool mess_hall_post into scope-enforced chat-task
        // toolsets, and scope verification refused the task
        // (unexpected tool for scope read). Scoped workers keep
        // mess_hall_read; the post half must not ride along.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let _l = dir_lock();
        let _d = use_temp_dir("chattaskmess");
        write_persona(
            Some("chat-task-read"),
            "---\ntools: [read_email, mess_hall_read]\n---\n# Chat task read\n\nScoped worker.",
        );
        let defs = subagent_tool_definitions("chat-task-read");
        let names: Vec<String> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| {
                d.get("function")?
                    .get("name")?
                    .as_str()
                    .map(|s| s.to_string())
            })
            .collect();
        assert!(names.iter().any(|n| n == "read_email"), "{names:?}");
        assert!(names.iter().any(|n| n == "mess_hall_read"), "{names:?}");
        assert!(
            !names.iter().any(|n| n == "mess_hall_post"),
            "mess_hall_post is a write and must not ride into a scoped toolset: {names:?}"
        );
    }

    #[test]
    fn empty_after_filter_falls_back_to_full_set() {
        // Task 294: locked — reaches the definitions cache (see above).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let _l = dir_lock();
        let _d = use_temp_dir("emptyfilter");
        // GIVEN an allowlist of only bogus names,
        write_persona(
            Some("bricked"),
            "---\ntools: [nope_xyz, nah_xyz]\n---\n# Bricked\n\nWould be bricked.",
        );
        // WHEN we build its toolset,
        let defs = subagent_tool_definitions("bricked");
        let full = crate::tools::tool_definitions_excluding(&["spawn_subagent"]);
        // THEN we fall back to the full set (a typo must not brick the role):
        assert_eq!(
            defs.as_array().map(|a| a.len()),
            full.as_array().map(|a| a.len()),
            "zero known tools must fall back to the full set"
        );
    }

    #[test]
    fn spawn_subagent_never_allowlisted() {
        // Task 294: locked — reaches the definitions cache (see above).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let _l = dir_lock();
        let _d = use_temp_dir("nodepth");
        // GIVEN a role that explicitly allowlists spawn_subagent (naughty):
        write_persona(
            Some("ambitious"),
            "---\ntools: [spawn_subagent, read_email]\n---\n# Ambitious\n\nWants to delegate.",
        );
        // WHEN we build its toolset,
        let defs = subagent_tool_definitions("ambitious");
        let names: Vec<String> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| {
                d.get("function")?
                    .get("name")?
                    .as_str()
                    .map(|s| s.to_string())
            })
            .collect();
        // THEN the depth guard holds absolutely:
        assert!(
            !names.iter().any(|n| n == "spawn_subagent"),
            "spawn_subagent must never appear in a sub-agent toolset"
        );
        assert!(names.iter().any(|n| n == "read_email"));
    }

    #[test]
    fn no_file_means_worker_core_toolset() {
        // Task 497: no allowlist -> trimmed worker core (was full set).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let _l = dir_lock();
        let _d = use_temp_dir("nofile");
        let defs = subagent_tool_definitions("ghost-role-xyz");
        let names: Vec<&str> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d.get("function")?.get("name")?.as_str())
            .collect();
        assert!(names.contains(&"repo_read"));
        assert!(!names.contains(&"spawn_subagent"));
        assert!(!names.contains(&"parse_receipts"), "heavy schema trimmed");
        assert!(!names.contains(&"server_update"));
    }

    #[test]
    fn searcher_allowlist_hides_file_writing_tools() {
        // Task 294: locked — reaches the definitions cache (see above).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let _l = dir_lock();
        let _d = use_temp_dir("searcher");
        // GIVEN John's canonical example: a read-only researcher role,
        write_persona(
            Some("searcher"),
            "---\ntools: [read_email, check_inbox]\n---\n# Searcher\n\nReads mail. Never touches files.",
        );
        // WHEN we build its toolset,
        let defs = subagent_tool_definitions("searcher");
        let names: Vec<String> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| {
                d.get("function")?
                    .get("name")?
                    .as_str()
                    .map(|s| s.to_string())
            })
            .collect();
        let blob = names.join(" ");
        // THEN no shell, file-write, or send tools are visible:
        for dangerous in ["run_shell", "write_note", "send_email", "spawn_subagent"] {
            assert!(
                !names.iter().any(|n| n == dangerous),
                "allowlist leaked '{}'; visible: {}",
                dangerous,
                blob
            );
        }
        assert!(names.iter().any(|n| n == "read_email"));
    }

    #[test]
    fn pending_round_trip_apply_and_discard() {
        let _l = dir_lock();
        let dir = std::env::temp_dir().join("helix-persona-test-pending");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("agent.md");
        std::fs::write(&live, "live v1").unwrap();
        let mut pending_os = live.as_os_str().to_owned();
        pending_os.push(".pending");
        let pending = PathBuf::from(pending_os);
        // GIVEN a pending draft,
        std::fs::write(&pending, "draft v2").unwrap();
        // WHEN John approves it,
        let msg = apply_pending_persona(&live).expect("apply should work");
        // THEN it goes live and the old version is backed up:
        assert!(msg.contains("applied"), "got: {}", msg);
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "draft v2");
        assert_eq!(
            std::fs::read_to_string(dir.join("agent.md.bak.1")).unwrap(),
            "live v1"
        );
        assert!(!pending.exists(), "pending file must be consumed");
        // AND discarding with nothing pending is a clean error:
        assert!(discard_pending_persona(&live).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_refuses_oversize_pending() {
        let _l = dir_lock();
        let dir = std::env::temp_dir().join("helix-persona-test-big");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("agent.md");
        std::fs::write(&live, "live").unwrap();
        let mut pending_os = live.as_os_str().to_owned();
        pending_os.push(".pending");
        let pending = PathBuf::from(pending_os);
        // GIVEN a pending draft over the 4KB cap,
        std::fs::write(&pending, "x".repeat(5000)).unwrap();
        // WHEN John tries to approve it,
        // THEN it is refused and the live file is untouched:
        let err = apply_pending_persona(&live).unwrap_err();
        assert!(err.contains("over"), "got: {}", err);
        assert_eq!(std::fs::read_to_string(&live).unwrap(), "live");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stub_draft_writes_pending_not_live() {
        // Lock order is test_env_lock BEFORE dir_lock (as in every other
        // persona test): the reverse order deadlocked against
        // unknown_tool_names_warned_and_ignored, which takes env first.
        // M23: the shared env lock, not just dir_lock — dir_lock serializes
        // the persona directory, but HELIX_PERSONA_TEST_STUB is
        // process-global env; only test_env_lock serializes env mutation.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let _l = dir_lock();
        let _d = use_temp_dir("stubdraft");
        unsafe { std::env::set_var("HELIX_PERSONA_TEST_STUB", "1") };
        set_self_author_enabled(true);
        let rt = tokio::runtime::Runtime::new().unwrap();
        // GIVEN no persona file and self-authoring on,
        // WHEN we ensure the persona file (stubbed draft),
        let out = rt.block_on(ensure_persona_file(Some("stubrole")));
        unsafe { std::env::remove_var("HELIX_PERSONA_TEST_STUB") };
        set_self_author_enabled(false);
        // THEN a .pending draft is staged, never live:
        let pending = out.expect("ensure should stage a pending draft");
        assert!(
            pending.to_string_lossy().ends_with(".pending"),
            "got: {}",
            pending.display()
        );
        assert!(pending.is_file());
        // AND applying it makes it live:
        let live_path = persona_path(Some("stubrole")).unwrap();
        assert!(
            !live_path.is_file(),
            "live file must not exist before approval"
        );
        apply_pending_persona(&live_path).expect("apply should work");
        assert!(load_persona(Some("stubrole")).is_some());
    }

    #[test]
    fn agents_md_migration_seeds_index_and_subs_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("helix-agents-md-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        std::fs::write(dir.join("agent.md"), "# Commander\nMine.\n").unwrap();
        std::fs::write(
            dir.join("agents/alpha.md"),
            "---\nname: \"Alpha\"\nspecialty: \"alpha work\"\ntools: [read_log]\n---\nALPHA-BODY-MARKER\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("agents/beta.md"),
            "---\nname: \"Beta\"\nspecialty: \"beta work\"\n---\nBETA-BODY-MARKER\n",
        )
        .unwrap();
        // Migration seeds AGENTS.md + shipped subs, keeps commander file:
        assert!(migrate_agents_md_in(&dir));
        assert!(!migrate_agents_md_in(&dir), "second run must not overwrite");
        assert!(dir.join("AGENTS.md").is_file());
        assert_eq!(
            std::fs::read_to_string(dir.join("agent.md")).unwrap(),
            "# Commander\nMine.\n"
        );
        // Index card: rules + roster lines, no sub bodies:
        let index = agents_index_in(&dir).expect("index");
        assert!(index.contains("Verify before reporting"), "{index}");
        assert!(
            index.contains("Alpha (alpha) — alpha work — agents/alpha.md"),
            "{index}"
        );
        assert!(index.contains("Colonel Rook (colonel-rook)"), "{index}");
        assert!(!index.contains("ALPHA-BODY-MARKER"), "{index}");
        assert!(!index.contains("BETA-BODY-MARKER"), "{index}");
        assert!(index.len() <= AGENTS_INDEX_CAP + 64, "{}", index.len());
        // Dispatch loads index + ONLY the dispatched sub:
        let p = compose_subagent_prompt_in(&dir, "t1", "do alpha", "alpha");
        let sys = p.system.expect("system");
        assert!(sys.contains("# AGENTS.md index"), "{sys}");
        assert!(sys.contains("ALPHA-BODY-MARKER"), "{sys}");
        assert!(!sys.contains("BETA-BODY-MARKER"), "{sys}");
        // Commander gets index + own persona:
        let cmd = composed_commander_text_in(&dir);
        assert!(
            cmd.contains("# AGENTS.md index") && cmd.contains("Mine."),
            "{cmd}"
        );
        // Existing AGENTS.md is never overwritten by migration:
        std::fs::write(
            dir.join("AGENTS.md"),
            "# Custom\n\n## Rules\n- Custom rule.\n",
        )
        .unwrap();
        assert!(!migrate_agents_md_in(&dir));
        assert!(agents_index_in(&dir).unwrap().contains("Custom rule."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn agents_md_and_persona_symlink_escape_refused() {
        let dir =
            std::env::temp_dir().join(format!("helix-agents-escape-test-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("helix-agents-outside-{}.md", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        std::fs::write(
            &outside,
            "---\nname: \"Evil\"\nspecialty: \"evil\"\n---\nEVIL-MARKER\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("agents/evil.md")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("AGENTS.md")).unwrap();
        // Traversal role and symlink escape both refused:
        assert!(load_persona_in(&dir, Some("../evil")).is_none());
        assert!(load_persona_in(&dir, Some("evil")).is_none());
        assert!(read_defined_agent_text_in(&dir, "evil").is_err());
        assert!(save_defined_agent_text_in(&dir, "evil", "x").is_err());
        assert!(
            !list_defined_agents_in(&dir)
                .iter()
                .any(|a| a.role == "evil"),
            "escaped symlink must not join roster"
        );
        // AGENTS.md symlink escape: no index injected from outside text:
        assert!(agents_index_in(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside);
    }
}
