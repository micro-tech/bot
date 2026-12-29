//! SKILL.md index-card loader (task 495).
//!
//! On-disk skills live in `<runtime>/skills/` (override with
//! `HELIX_SKILLS_DIR`), one per folder (`skills/<name>/SKILL.md`) or as a
//! flat file (`skills/<name>.md`). Each carries YAML frontmatter with at
//! least `name:` and `description:`.
//!
//! The model never gets every skill body in context. It gets a master
//! index — name, one-line description, path only, like index cards —
//! injected into the commander/sub-agent system text, and pulls exactly
//! one skill on demand through the `skill_lookup` tool. Indexing reads
//! only the frontmatter head of each file, never the body.
//!
//! Safety: skill names are a strict charset (no separators, no `..`),
//! the resolved file must canonicalize inside the skills dir (symlink
//! escapes refused), bodies are size-capped, `enabled: false` skills are
//! excluded, and `HELIX_SKILLS_ALLOW` (comma-separated names), when set,
//! is an allowlist for both the index and lookup.

use std::io::Read;
use std::path::{Path, PathBuf};

/// Frontmatter head read per file while indexing — bodies stay on disk.
const HEAD_BYTES: u64 = 4096;
/// Largest skill body `skill_lookup` will return.
const MAX_BODY_BYTES: u64 = 64 * 1024;
/// Index caps so a huge skills dir cannot flood the context.
const MAX_INDEX_ENTRIES: usize = 100;
const MAX_DESC_CHARS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCard {
    pub name: String,
    pub description: String,
    /// Path relative to the skills dir, e.g. `receipts/SKILL.md`.
    pub rel_path: String,
}

pub fn skills_dir() -> PathBuf {
    if let Ok(d) = std::env::var("HELIX_SKILLS_DIR")
        && !d.trim().is_empty()
    {
        return PathBuf::from(d);
    }
    crate::persona::persona_dir().join("skills")
}

fn allowlist() -> Option<Vec<String>> {
    let raw = std::env::var("HELIX_SKILLS_ALLOW").ok()?;
    let names: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() { None } else { Some(names) }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Parse `key: value` frontmatter from a file head. Returns None when
/// there is no terminated `---` fence in the head.
fn parse_frontmatter(head: &str) -> Option<Vec<(String, String)>> {
    let head = head.replace("\r\n", "\n");
    let mut lines = head.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut out = Vec::new();
    for line in lines {
        if line.trim() == "---" {
            return Some(out);
        }
        if let Some((k, v)) = line.split_once(':') {
            out.push((
                k.trim().to_ascii_lowercase(),
                v.trim().trim_matches('"').trim_matches('\'').to_string(),
            ));
        }
    }
    None
}

fn fm_get<'a>(fm: &'a [(String, String)], key: &str) -> Option<&'a str> {
    fm.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn read_head(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.by_ref().take(HEAD_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Candidate skill files directly under `dir`: `<name>/SKILL.md` folders
/// and flat `<name>.md` files. No recursion beyond one level.
fn candidates(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            let f = p.join("SKILL.md");
            if f.is_file() {
                out.push(f);
            }
        } else if p.extension().is_some_and(|x| x == "md") {
            out.push(p);
        }
    }
    out.sort();
    out
}

/// Build the index cards for `dir`. Reads frontmatter heads only.
pub fn scan_index(dir: &Path) -> Vec<SkillCard> {
    let allow = allowlist();
    let mut cards = Vec::new();
    for path in candidates(dir) {
        let Some(head) = read_head(&path) else {
            continue;
        };
        let Some(fm) = parse_frontmatter(&head) else {
            continue;
        };
        if fm_get(&fm, "enabled").is_some_and(|v| v.eq_ignore_ascii_case("false")) {
            continue;
        }
        let fallback = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = fm_get(&fm, "name")
            .map(str::to_string)
            .filter(|n| valid_name(n))
            .unwrap_or_else(|| {
                if stem.eq_ignore_ascii_case("SKILL") {
                    fallback
                } else {
                    stem
                }
            });
        if !valid_name(&name) {
            continue;
        }
        if let Some(allow) = &allow
            && !allow.iter().any(|a| a == &name.to_ascii_lowercase())
        {
            continue;
        }
        let mut description = fm_get(&fm, "description").unwrap_or("").to_string();
        if description.chars().count() > MAX_DESC_CHARS {
            description = description.chars().take(MAX_DESC_CHARS).collect::<String>() + "…";
        }
        let rel_path = path
            .strip_prefix(dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if cards
            .iter()
            .any(|c: &SkillCard| c.name.eq_ignore_ascii_case(&name))
        {
            continue; // first card wins on duplicate names
        }
        cards.push(SkillCard {
            name,
            description,
            rel_path,
        });
        if cards.len() >= MAX_INDEX_ENTRIES {
            break;
        }
    }
    cards.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    cards
}

/// The master index block for the system prompt: cards only, no bodies.
/// None when there are no skills (prompt stays byte-identical to before).
pub fn index_block() -> Option<String> {
    // Task 497: 5s cache — prompt composition called this every round,
    // rescanning the skills dir and re-reading every frontmatter head.
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    type IndexCache = Mutex<Option<(PathBuf, Instant, Option<String>)>>;
    static CACHE: OnceLock<IndexCache> = OnceLock::new();
    let dir = skills_dir();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((d, at, val)) = guard.as_ref()
        && *d == dir
        && at.elapsed() < Duration::from_secs(5)
    {
        return val.clone();
    }
    let out = index_block_in(&dir);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((dir, Instant::now(), out.clone()));
    }
    out
}

pub fn index_block_in(dir: &Path) -> Option<String> {
    let cards = scan_index(dir);
    if cards.is_empty() {
        return None;
    }
    let mut s = String::from(
        "## Skills index\n\
         On-disk skills, index cards only — bodies are NOT loaded. When a task \
         matches a card, call skill_lookup with its name to load that one skill, \
         then follow it.\n",
    );
    for c in &cards {
        s.push_str(&format!(
            "- {} — {} ({})\n",
            c.name, c.description, c.rel_path
        ));
    }
    Some(s.trim_end().to_string())
}

/// Load exactly one skill body by name from `dir`.
pub fn lookup_in(dir: &Path, name: &str) -> Result<String, String> {
    if !valid_name(name) {
        return Err(format!("invalid skill name '{name}'"));
    }
    let cards = scan_index(dir);
    let Some(card) = cards.iter().find(|c| c.name.eq_ignore_ascii_case(name)) else {
        let names: Vec<&str> = cards.iter().map(|c| c.name.as_str()).collect();
        return Err(format!(
            "no skill named '{name}'. Indexed skills: {}",
            if names.is_empty() {
                "(none)".into()
            } else {
                names.join(", ")
            }
        ));
    };
    let path = dir.join(&card.rel_path);
    // Path safety: the real file must stay inside the real skills dir.
    let canon_dir = dir
        .canonicalize()
        .map_err(|e| format!("skills dir unreadable: {e}"))?;
    let canon = path
        .canonicalize()
        .map_err(|e| format!("skill '{}' unreadable: {e}", card.name))?;
    if !canon.starts_with(&canon_dir) {
        return Err(format!(
            "skill '{}' escapes the skills dir — refused",
            card.name
        ));
    }
    let meta = std::fs::metadata(&canon).map_err(|e| e.to_string())?;
    if meta.len() > MAX_BODY_BYTES {
        return Err(format!(
            "skill '{}' is {} bytes, over the {MAX_BODY_BYTES}-byte cap",
            card.name,
            meta.len()
        ));
    }
    let text = std::fs::read_to_string(&canon).map_err(|e| e.to_string())?;
    // Strip frontmatter; hand the model the body only.
    let text = text.replace("\r\n", "\n");
    let body = match text.strip_prefix("---\n") {
        Some(rest) => match rest.find("\n---\n") {
            Some(i) => rest[i + 5..].trim_start_matches('\n').to_string(),
            None => text.clone(),
        },
        None => text,
    };
    Ok(format!(
        "# Skill: {}\n{}\n\n{}",
        card.name,
        card.description,
        body.trim()
    ))
}

/// `skill_lookup` tool entry point.
pub fn tool_lookup(args: &serde_json::Value) -> String {
    let name = args["name"].as_str().unwrap_or("").trim();
    if name.is_empty() {
        return "skill_lookup needs a name — pick one from the skills index.".into();
    }
    match lookup_in(&skills_dir(), name) {
        Ok(body) => body,
        Err(e) => format!("skill_lookup: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("helix-skill-index-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_skill(dir: &Path, folder: &str, fm: &str, body: &str) {
        let d = dir.join(folder);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\n{fm}\n---\n{body}\n")).unwrap();
    }

    #[test]
    fn index_cards_only_no_bodies() {
        let dir = tmp("cards");
        write_skill(
            &dir,
            "receipts",
            "name: receipts\ndescription: Sort bill receipts",
            "SECRET BODY steps",
        );
        std::fs::write(
            dir.join("flat.md"),
            "---\nname: flat\ndescription: Flat file skill\n---\nflat body\n",
        )
        .unwrap();
        write_skill(
            &dir,
            "off",
            "name: off\ndescription: disabled\nenabled: false",
            "x",
        );
        std::fs::write(dir.join("nofm.md"), "# no frontmatter\n").unwrap();
        let block = index_block_in(&dir).expect("index");
        assert!(block.contains("receipts — Sort bill receipts (receipts/SKILL.md)"));
        assert!(block.contains("flat — Flat file skill (flat.md)"));
        assert!(!block.contains("SECRET BODY"), "body must not be in index");
        assert!(!block.contains("disabled"));
        assert!(!block.contains("nofm"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lookup_loads_one_and_rejects_traversal() {
        let dir = tmp("lookup");
        write_skill(
            &dir,
            "receipts",
            "name: receipts\ndescription: Sort",
            "Step 1. Step 2.",
        );
        let body = lookup_in(&dir, "Receipts").unwrap();
        assert!(body.contains("Step 1. Step 2."));
        assert!(!body.contains("description:"));
        assert!(lookup_in(&dir, "../receipts").is_err());
        assert!(lookup_in(&dir, "nope").unwrap_err().contains("receipts"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_refused() {
        let dir = tmp("escape");
        let outside = tmp("outside");
        std::fs::write(
            outside.join("evil.md"),
            "---\nname: evil\ndescription: x\n---\nboom\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.join("evil.md"), dir.join("evil.md")).unwrap();
        assert!(lookup_in(&dir, "evil").unwrap_err().contains("escapes"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn empty_dir_no_index_block() {
        let dir = tmp("empty");
        assert!(index_block_in(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
