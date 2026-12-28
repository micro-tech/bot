//! Server update scripts (task 487): Helix calls John's fixed update
//! scripts on his Proxmox guests over SSH.
//!
//! Safety shape, deliberately narrow:
//! - Host allowlist is compiled in (six LAN guests); no host argument can
//!   reach any other machine.
//! - Script allowlist is compiled in: `update-linux.sh` on every host,
//!   `update-ollama.sh` only on the Ollama host (.149). No arbitrary
//!   command, path, or argument ever reaches SSH.
//! - The model-facing tool only STAGES a pending request. Execution
//!   happens solely from John's `/updates run <id>` slash command, so a
//!   model (or injected content) cannot approve its own update run.
//! - Pending requests are claimed by rename before execution, so an id
//!   can never run twice.
//! - SSH is BatchMode + StrictHostKeyChecking; a host whose key is not
//!   already trusted fails closed instead of prompting.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct UpdateHost {
    pub name: &'static str,
    pub ip: &'static str,
    pub ollama: bool,
}

pub const HOSTS: &[UpdateHost] = &[
    UpdateHost {
        name: "ollama",
        ip: "192.168.1.149",
        ollama: true,
    },
    UpdateHost {
        name: "voice",
        ip: "192.168.1.142",
        ollama: false,
    },
    UpdateHost {
        name: "adguard",
        ip: "192.168.1.53",
        ollama: false,
    },
    UpdateHost {
        name: "helix",
        ip: "192.168.1.168",
        ollama: false,
    },
    UpdateHost {
        name: "okf",
        ip: "192.168.1.106",
        ollama: false,
    },
    UpdateHost {
        name: "home-assistant",
        ip: "192.168.1.154",
        ollama: false,
    },
];

fn find_host(key: &str) -> Option<&'static UpdateHost> {
    let key = key.trim().to_lowercase();
    HOSTS.iter().find(|h| h.name == key || h.ip == key)
}

/// Resolve (host, script filename) or explain the refusal. This is the
/// single validation gate used both when staging and again before the
/// SSH call, so a hand-edited pending file cannot widen the allowlist.
fn validate(
    host_key: &str,
    script_key: &str,
) -> Result<(&'static UpdateHost, &'static str), String> {
    let host = find_host(host_key).ok_or_else(|| {
        format!(
            "Unknown update host '{}'. Allowlist: {}",
            host_key,
            HOSTS
                .iter()
                .map(|h| format!("{} ({})", h.name, h.ip))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let script = match script_key.trim().to_lowercase().as_str() {
        "linux" | "update-linux" | "update-linux.sh" => "update-linux.sh",
        "ollama" | "update-ollama" | "update-ollama.sh" => {
            if !host.ollama {
                return Err(format!(
                    "update-ollama.sh is only allowed on ollama (192.168.1.149), not {} ({})",
                    host.name, host.ip
                ));
            }
            "update-ollama.sh"
        }
        other => {
            return Err(format!(
                "Unknown update script '{}'. Allowed: linux (update-linux.sh), ollama (update-ollama.sh, .149 only)",
                other
            ));
        }
    };
    Ok((host, script))
}

#[derive(Serialize, Deserialize)]
struct PendingUpdate {
    id: String,
    host: String,
    script: String,
    staged_unix: u64,
}

fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("HELIX_SERVER_UPDATE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".helix").join("server-updates")
}

fn pending_path(id: &str) -> Option<PathBuf> {
    // Ids are generated here; anything path-like is refused outright.
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(state_dir().join(format!("{}.json", id)))
}

fn stage(host_key: &str, script_key: &str) -> String {
    let (host, script) = match validate(host_key, script_key) {
        Ok(v) => v,
        Err(e) => return format!("server_update refused: {}", e),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let id = format!("upd-{}-{}", now.as_secs(), now.subsec_nanos() % 1_000_000);
    let pending = PendingUpdate {
        id: id.clone(),
        host: host.name.to_string(),
        script: script.to_string(),
        staged_unix: now.as_secs(),
    };
    let dir = state_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return format!("server_update: cannot create {}: {}", dir.display(), e);
    }
    let Some(path) = pending_path(&id) else {
        return "server_update: bad generated id".to_string();
    };
    match serde_json::to_string_pretty(&pending)
        .map_err(|e| e.to_string())
        .and_then(|body| std::fs::write(&path, body).map_err(|e| e.to_string()))
    {
        Ok(()) => format!(
            "Staged update {}: {} on {} ({}). Nothing has run. John approves and runs it with: /updates run {}",
            id, script, host.name, host.ip, id
        ),
        Err(e) => format!("server_update: cannot stage {}: {}", id, e),
    }
}

pub fn list_pending() -> String {
    let dir = state_dir();
    let mut lines = vec!["Update hosts (allowlist):".to_string()];
    for h in HOSTS {
        lines.push(format!(
            "  {} ({}) — update-linux.sh{}",
            h.name,
            h.ip,
            if h.ollama { " + update-ollama.sh" } else { "" }
        ));
    }
    let mut pending: Vec<PendingUpdate> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json")
                && let Ok(body) = std::fs::read_to_string(&path)
                && let Ok(p) = serde_json::from_str::<PendingUpdate>(&body)
            {
                pending.push(p);
            }
        }
    }
    pending.sort_by_key(|p| p.staged_unix);
    if pending.is_empty() {
        lines.push("No pending update requests.".to_string());
    } else {
        lines.push(format!("Pending update requests ({}):", pending.len()));
        for p in pending {
            lines.push(format!(
                "  [{}] {} on {} — run with /updates run {}",
                p.id, p.script, p.host, p.id
            ));
        }
    }
    lines.join("\n")
}

pub fn discard(id: &str) -> String {
    let Some(path) = pending_path(id) else {
        return format!("Invalid update id '{}'.", id);
    };
    match std::fs::remove_file(&path) {
        Ok(()) => format!("Discarded pending update {}.", id),
        Err(_) => format!("No pending update '{}'.", id),
    }
}

fn ssh_user() -> String {
    std::env::var("HELIX_UPDATE_SSH_USER")
        .ok()
        .filter(|u| {
            !u.trim().is_empty()
                && u.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
        .unwrap_or_else(|| "cobble".to_string())
}

/// Execute a staged update. Called only from John's `/updates run`
/// slash command — never from the model-facing tool.
pub fn run_pending(id: &str) -> String {
    let Some(path) = pending_path(id) else {
        return format!("Invalid update id '{}'.", id);
    };
    // Claim by rename first: the same id can never execute twice, even
    // if two approvals race.
    let claimed = path.with_extension("running");
    if std::fs::rename(&path, &claimed).is_err() {
        return format!(
            "No pending update '{}' (already run, discarded, or never staged).",
            id
        );
    }
    let body = std::fs::read_to_string(&claimed).unwrap_or_default();
    let pending: PendingUpdate = match serde_json::from_str(&body) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_file(&claimed);
            return format!("Pending update {} is unreadable: {}", id, e);
        }
    };
    // Re-validate against the compiled allowlist at execution time.
    let (host, script) = match validate(&pending.host, &pending.script) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&claimed);
            return format!("Update {} refused at run time: {}", id, e);
        }
    };
    let target = format!("{}@{}", ssh_user(), host.ip);
    let remote = format!("~/{}", script);
    let timeout = Duration::from_secs(
        std::env::var("HELIX_UPDATE_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1800),
    );
    let started = Instant::now();
    let child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=yes",
            &target,
            &remote,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&claimed);
            return format!("Update {} on {}: cannot start ssh: {}", id, host.name, e);
        }
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => break None,
        }
    };
    let output = child.wait_with_output().ok();
    let _ = std::fs::remove_file(&claimed);
    let tail = |bytes: &[u8]| -> String {
        let text = String::from_utf8_lossy(bytes);
        let trimmed = text.trim();
        if trimmed.chars().count() > 2000 {
            let kept: String = trimmed
                .chars()
                .skip(trimmed.chars().count() - 2000)
                .collect();
            format!("…{}", kept)
        } else {
            trimmed.to_string()
        }
    };
    match (status, output) {
        (Some(status), Some(out)) => {
            let mut report = format!(
                "Update {} {} on {} ({}) finished in {}s, exit {}.",
                id,
                script,
                host.name,
                host.ip,
                started.elapsed().as_secs(),
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string())
            );
            let stdout = tail(&out.stdout);
            let stderr = tail(&out.stderr);
            if !stdout.is_empty() {
                report.push_str(&format!("\nstdout (tail):\n{}", stdout));
            }
            if !stderr.is_empty() {
                report.push_str(&format!("\nstderr (tail):\n{}", stderr));
            }
            report
        }
        _ => format!(
            "Update {} {} on {} ({}) timed out after {}s and was killed. Check the host before retrying.",
            id,
            script,
            host.name,
            host.ip,
            timeout.as_secs()
        ),
    }
}

/// Model-facing tool: list hosts/pending, or stage a request. It can
/// never execute — execution is John's slash command only.
pub fn server_update(args: &Value) -> String {
    let action = args["action"].as_str().unwrap_or("list").to_lowercase();
    match action.as_str() {
        "list" | "status" => list_pending(),
        "stage" | "request" => {
            let host = args["host"].as_str().unwrap_or("");
            let script = args["script"].as_str().unwrap_or("linux");
            if host.is_empty() {
                return "server_update stage needs a host (ollama, voice, adguard, helix, okf, home-assistant).".to_string();
            }
            stage(host, script)
        }
        other => format!(
            "server_update action '{}' not allowed. Use list or stage; execution is Johns /updates run slash command only.",
            other
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_temp_dir<T>(f: impl FnOnce() -> T) -> T {
        // Shared env lock pattern used elsewhere in this crate.
        let _guard = crate::tools::subagent_tool::test_env_lock();
        let dir = std::env::temp_dir().join(format!(
            "helix-server-updates-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        unsafe { std::env::set_var("HELIX_SERVER_UPDATE_DIR", &dir) };
        let out = f();
        unsafe { std::env::remove_var("HELIX_SERVER_UPDATE_DIR") };
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn allowlist_hosts_and_scripts() {
        assert!(validate("ollama", "ollama").is_ok());
        assert!(validate("192.168.1.149", "linux").is_ok());
        assert!(validate("voice", "linux").is_ok());
        assert!(validate("home-assistant", "update-linux.sh").is_ok());
        // ollama script only on .149
        assert!(validate("voice", "ollama").is_err());
        // no other hosts, no other scripts, no shell tricks
        assert!(validate("192.168.1.1", "linux").is_err());
        assert!(validate("ollama; rm -rf /", "linux").is_err());
        assert!(validate("ollama", "rm -rf /").is_err());
        assert!(validate("ollama", "../../etc/passwd").is_err());
    }

    #[test]
    fn stage_then_list_then_discard() {
        with_temp_dir(|| {
            let out = server_update(&serde_json::json!({
                "action": "stage", "host": "adguard", "script": "linux"
            }));
            assert!(out.contains("Nothing has run"), "{}", out);
            assert!(out.contains("/updates run upd-"), "{}", out);
            let listed = list_pending();
            assert!(listed.contains("update-linux.sh on adguard"), "{}", listed);
            let id = listed
                .split("[upd-")
                .nth(1)
                .and_then(|s| s.split(']').next())
                .map(|s| format!("upd-{}", s))
                .expect("pending id");
            assert!(discard(&id).contains("Discarded"));
            assert!(list_pending().contains("No pending"));
            // discarded id cannot run
            assert!(run_pending(&id).contains("No pending"));
        });
    }

    #[test]
    fn tool_cannot_execute() {
        with_temp_dir(|| {
            for action in ["run", "execute", "approve"] {
                let out = server_update(&serde_json::json!({
                    "action": action, "host": "ollama", "script": "linux"
                }));
                assert!(out.contains("not allowed"), "{} -> {}", action, out);
            }
        });
    }

    #[test]
    fn bad_ids_refused() {
        assert!(pending_path("../etc/passwd").is_none());
        assert!(pending_path("a/b").is_none());
        assert!(pending_path("").is_none());
        assert!(pending_path("upd-1-2").is_some());
    }
}
