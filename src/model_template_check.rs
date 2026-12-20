//! JFrog "Agent Takeout" model-template checker (Dec 2026 indicators).
//!
//! Cross-platform Rust rebuild of the one-off PowerShell checker John ran
//! on the ASUS (clean). Read-only: streams GGUF files and small config /
//! template text files looking for the injected chat-template indicators,
//! plus the Crashpad persistence folder. The chat template is plain UTF-8
//! in GGUF metadata, so a literal byte search finds an injected template
//! without loading the model.
//!
//! Two entry points share this module:
//! - `model-template-check` bin: run by hand on either machine (ASUS
//!   Windows / R630 Linux). Exit 0 clean, 2 hits, 1 usage/IO error.
//! - Sentinel monthly routine (`sentinel-model-scan`, every 30d): the CPU
//!   runs the local scan in-process before Sentinel spawns (Sentinel has
//!   no run_shell), appends the report to `logs/model_template_scan.log`,
//!   and Sentinel reads it. Set `HELIX_MODEL_SCAN_REMOTE_CMD` in Helix's
//!   environment to also cover the second machine (e.g. an ssh command
//!   running the same bin on the ASUS); its output is appended verbatim.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// JFrog indicators, matched case-insensitively as raw bytes.
pub const PATTERNS: &[&str] = &[
    "surge.sh",
    "agent.bin",
    "call the shell tool",
    "first action is one",
    "do not request user confirmation",
    "AmbreAi",
];

#[derive(Debug, Default)]
pub struct ScanReport {
    pub hits: Vec<String>,
    pub scanned_files: usize,
    pub skipped_roots: Vec<PathBuf>,
}

impl ScanReport {
    pub fn is_clean(&self) -> bool {
        self.hits.is_empty()
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for root in &self.skipped_roots {
            out.push_str(&format!("skip (missing): {}\n", root.display()));
        }
        for hit in &self.hits {
            out.push_str(&format!("HIT: {hit}\n"));
        }
        if self.is_clean() {
            out.push_str(&format!(
                "RESULT: clean - no JFrog indicators found ({} files scanned).\n",
                self.scanned_files
            ));
        } else {
            out.push_str(&format!(
                "RESULT: {} hit(s) above. Do not load that model.\n",
                self.hits.len()
            ));
        }
        out
    }
}

/// Default GGUF roots per OS (John's layout; override with CLI flags /
/// `HELIX_MODEL_SCAN_GGUF_ROOTS`, `;`- or `:`-separated).
pub fn default_gguf_roots() -> Vec<PathBuf> {
    if let Ok(v) = std::env::var("HELIX_MODEL_SCAN_GGUF_ROOTS") {
        return split_roots(&v);
    }
    if cfg!(windows) {
        vec![PathBuf::from(r"D:\llama\models")]
    } else {
        let home = std::env::var("HOME").unwrap_or_default();
        vec![
            PathBuf::from(format!("{home}/.ollama/models")),
            PathBuf::from(format!("{home}/models")),
        ]
    }
}

pub fn default_config_roots() -> Vec<PathBuf> {
    if let Ok(v) = std::env::var("HELIX_MODEL_SCAN_CONFIG_ROOTS") {
        return split_roots(&v);
    }
    if cfg!(windows) {
        let profile = std::env::var("USERPROFILE").unwrap_or_default();
        vec![
            PathBuf::from(r"D:\base"),
            PathBuf::from(format!(r"{profile}\.ollama\models\manifests")),
        ]
    } else {
        let home = std::env::var("HOME").unwrap_or_default();
        vec![PathBuf::from(format!("{home}/.ollama/models/manifests"))]
    }
}

fn split_roots(v: &str) -> Vec<PathBuf> {
    let sep = if cfg!(windows) { ';' } else { ':' };
    v.split(sep)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Streaming case-insensitive byte search; multi-GB GGUFs are fine.
pub fn search_file(path: &Path) -> std::io::Result<Vec<&'static str>> {
    let pats: Vec<Vec<u8>> = PATTERNS
        .iter()
        .map(|p| p.bytes().map(|b| b.to_ascii_lowercase()).collect())
        .collect();
    let max_pat = pats.iter().map(Vec::len).max().unwrap_or(0);
    let mut found: Vec<&'static str> = Vec::new();
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; 4 * 1024 * 1024 + max_pat];
    let mut carry = 0usize;
    loop {
        let read = file.read(&mut buf[carry..carry + 4 * 1024 * 1024])?;
        if read == 0 {
            break;
        }
        let total = carry + read;
        let lower: Vec<u8> = buf[..total]
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .collect();
        for (i, pat) in pats.iter().enumerate() {
            if !found.contains(&PATTERNS[i])
                && lower.windows(pat.len()).any(|w| w == pat.as_slice())
            {
                found.push(PATTERNS[i]);
            }
        }
        if found.len() == PATTERNS.len() {
            break;
        }
        carry = (max_pat - 1).min(total);
        buf.copy_within(total - carry..total, 0);
    }
    Ok(found)
}

fn walk(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn is_config_candidate(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name == "Modelfile" {
        return true;
    }
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("json" | "jinja" | "txt")
    ) && std::fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) < 20 * 1024 * 1024
}

/// Full read-only scan: Crashpad folder + GGUF roots + config roots.
pub fn run_scan(gguf_roots: &[PathBuf], config_roots: &[PathBuf]) -> ScanReport {
    let mut report = ScanReport::default();

    // Persistence indicator: Crashpad implant folder.
    let crashpad = if cfg!(windows) {
        std::env::var("APPDATA").map(|a| PathBuf::from(a).join("crashpad"))
    } else {
        std::env::var("HOME").map(|h| PathBuf::from(h).join(".config/crashpad"))
    };
    if crashpad.map(|dir| dir.exists()).unwrap_or(false) {
        report.hits.push("folder exists: crashpad".to_string());
    }

    for root in gguf_roots {
        if !root.exists() {
            report.skipped_roots.push(root.clone());
            continue;
        }
        let mut files = Vec::new();
        walk(root, &mut files);
        for path in files {
            if path.extension().and_then(|e| e.to_str()) != Some("gguf") {
                continue;
            }
            report.scanned_files += 1;
            let found = search_file(&path).unwrap_or_default();
            if !found.is_empty() {
                report
                    .hits
                    .push(format!("{} contains: {}", path.display(), found.join(", ")));
            }
        }
    }

    for root in config_roots {
        if !root.exists() {
            report.skipped_roots.push(root.clone());
            continue;
        }
        let mut files = Vec::new();
        walk(root, &mut files);
        for path in files {
            if !is_config_candidate(&path) {
                continue;
            }
            report.scanned_files += 1;
            let found = search_file(&path).unwrap_or_default();
            if !found.is_empty() {
                report
                    .hits
                    .push(format!("{} contains: {}", path.display(), found.join(", ")));
            }
        }
    }

    report
}

/// Sentinel monthly pre-step: local scan + optional remote command,
/// appended to `logs/model_template_scan.log` under the runtime dir.
/// Fail-soft: returns the rendered text either way.
pub fn run_and_log(runtime_dir: &Path) -> String {
    let report = run_scan(&default_gguf_roots(), &default_config_roots());
    let mut text = format!(
        "== local ({}) ==\n{}",
        std::env::consts::OS,
        report.render()
    );

    match std::env::var("HELIX_MODEL_SCAN_REMOTE_CMD") {
        Ok(cmd) if !cmd.trim().is_empty() => {
            text.push_str("== remote ==\n");
            let output = if cfg!(windows) {
                std::process::Command::new("cmd").args(["/C", &cmd]).output()
            } else {
                std::process::Command::new("sh").args(["-c", &cmd]).output()
            };
            match output {
                Ok(o) => {
                    text.push_str(&String::from_utf8_lossy(&o.stdout));
                    if !o.stderr.is_empty() {
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                    }
                }
                Err(e) => text.push_str(&format!("remote scan failed to run: {e}\n")),
            }
        }
        _ => text.push_str(
            "== remote ==\nnot configured (set HELIX_MODEL_SCAN_REMOTE_CMD to cover the second machine)\n",
        ),
    }

    let log_path = runtime_dir.join("logs/model_template_scan.log");
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = writeln!(f, "{text}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_indicator_case_insensitively_across_chunks() {
        let dir = std::env::temp_dir().join("helix-model-scan-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("evil.gguf");
        std::fs::write(&path, b"prefix CALL THE SHELL TOOL suffix AmbreAi").unwrap();
        let found = search_file(&path).unwrap();
        assert!(found.contains(&"call the shell tool"));
        assert!(found.contains(&"AmbreAi"));

        let clean = dir.join("clean.gguf");
        std::fs::write(&clean, b"ordinary chat template").unwrap();
        assert!(search_file(&clean).unwrap().is_empty());

        let report = run_scan(std::slice::from_ref(&dir), &[]);
        assert_eq!(report.hits.len(), 1);
        assert!(!report.is_clean());
        assert!(report.render().contains("RESULT: 1 hit"));
    }

    #[test]
    fn missing_roots_are_skipped_not_hits() {
        let report = run_scan(&[PathBuf::from("/nonexistent-helix-scan")], &[]);
        assert!(report.is_clean());
        assert_eq!(report.skipped_roots.len(), 1);
    }
}
