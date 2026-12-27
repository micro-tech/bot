/// Helix/OS Installer
/// Authors: john mcconnell john.microtech@gmail.com
/// Repository: https://github.com/micro-tech/grok-cli
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

// Task 295: the chat-mcp hook lives in the shared lib module (same pattern
// as the main binary's `mod` declarations) so it compiles and tests through
// the lib even though this installer binary itself is blocked by task 262
// on a fresh checkout (see the include_str! lines below).
#[path = "../browser_install.rs"]
mod browser_install;
#[path = "../chat_mcp_install.rs"]
mod chat_mcp_install;

// The early exit below intentionally makes the Linux body unreachable
// on Windows; allow it so Windows CI (clippy -D warnings) stays green.
#[allow(unreachable_code)]
fn main() {
    // The installer is Linux-only (systemd service, /etc/helix, chown).
    // On Windows `id` does not exist, so the old code re-executed via
    // `sudo` — recursing under Win11 sudo, or panicking without it
    // (task 398 / M8). Fail cleanly instead: on Windows, run Helix from
    // source (cargo run) or under WSL2.
    #[cfg(windows)]
    {
        eprintln!(
            "Helix installer runs on Linux only: it installs a systemd service under /etc/helix. On Windows, run Helix from source (cargo run) or under WSL2."
        );
        std::process::exit(1);
    }

    let args: Vec<String> = env::args().collect();

    // ─────────────────────────────────────────────────────────────────────
    // Privilege escalation (critical fix for server installs)
    // If we're not root, re-execute ourselves under sudo.
    // This prompts the user ONCE for the sudo password instead of
    // triggering repeated Polkit dialogs for every systemctl call.
    // ─────────────────────────────────────────────────────────────────────
    // Unix only: on Windows main() already exited above (task 398 / M8).
    #[cfg(unix)]
    if !is_root() {
        println!("Not running as root — requesting sudo privileges...");
        println!("  (You should only be prompted for your password once.)\n");

        let exe = env::current_exe().expect("could not determine installer path");

        let status = Command::new("sudo")
            .arg(&exe)
            .args(&args[1..]) // forward any --uninstall etc.
            .status()
            .expect("failed to execute installer via sudo");

        std::process::exit(status.code().unwrap_or(1));
    }

    if args.len() > 1 && args[1] == "--uninstall" {
        uninstall();
    } else {
        install();
    }
}

// ---------------------------------------------------------------------------
// Privilege helpers (critical on Linux to avoid Polkit hangs)
// ---------------------------------------------------------------------------

/// Returns true if the current process is running as root (uid 0).
/// Uses the `id -u` command so we don't need extra crates.
/// Unix only (task 398 / M8): on Windows main() exits before this is
/// ever called, so the `id` command is never attempted there.
#[cfg(unix)]
fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok().map(|s| s.trim() == "0"))
        .unwrap_or(false)
}

/// Run a systemctl command.
///
/// main() already re-execs under sudo if we weren't root, so we are root here.
/// We keep the wrapper for logging + future-proofing.
fn run_systemctl(args: &[&str]) -> Result<std::process::ExitStatus, String> {
    let mut cmd = Command::new("systemctl");
    cmd.args(args);
    cmd.status()
        .map_err(|e| format!("failed to execute systemctl: {}", e))
}

// ---------------------------------------------------------------------------
// Dynamic user / directory helpers (the #1 reason services fail after rename)
// ---------------------------------------------------------------------------

/// Returns the non-root user the service should run as.
/// Preference order: SUDO_USER (best when run via sudo) → $USER → fallback "helix".
fn get_runtime_user() -> String {
    if let Ok(u) = std::env::var("SUDO_USER")
        && !u.is_empty()
        && u != "root"
    {
        return u;
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "helix".to_string())
}

/// Returns the primary WorkingDirectory for the service.
/// - Dedicated "helix" user → /opt/helix (clean server layout)
/// - Normal user → /home/<user>/helix
fn get_primary_runtime_dir(user: &str) -> String {
    if user == "helix" || user == "root" {
        "/opt/helix".to_string()
    } else {
        format!("/home/{}/helix", user)
    }
}

/// Convenience wrapper that prints what it's doing.
fn systemctl(args: &[&str]) {
    println!("→ systemctl {}", args.join(" "));
    match run_systemctl(args) {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!(
            "   (systemctl {} exited with status {})",
            args.join(" "),
            status
        ),
        Err(e) => eprintln!("   WARNING: {}", e),
    }
}

/// Returns the default systemd unit content (used when no helix.service is present in source).
fn create_default_service() -> String {
    let user = get_runtime_user();
    let home = get_primary_runtime_dir(&user);

    format!(
        r#"[Unit]
Description=Helix Agent Service
After=network.target

[Service]
Type=simple
User={user}
WorkingDirectory={home}
ExecStart=/usr/local/bin/helix
Restart=always
RestartSec=5
Environment=RUST_LOG=info
# Uncomment the next line if you prefer an EnvironmentFile instead of inline vars
# EnvironmentFile={home}/.env

[Install]
WantedBy=multi-user.target
"#,
        user = user,
        home = home
    )
}

// ---------------------------------------------------------------------------
// Source directory discovery
// ---------------------------------------------------------------------------

/// Walk up the directory tree looking for the project root.
/// A directory qualifies when it has `Cargo.toml` AND either
/// `config.toml` or `target/release/helix`.
fn get_source_dir() -> PathBuf {
    fn is_project_root(p: &Path) -> bool {
        p.join("Cargo.toml").exists()
            && (p.join("config.toml").exists() || p.join("target/release/helix").exists())
    }

    // 1. Walk up from CWD.
    if let Ok(cwd) = env::current_dir() {
        let mut candidate = cwd;
        loop {
            if is_project_root(&candidate) {
                return candidate;
            }
            match candidate.parent() {
                Some(p) => candidate = p.to_path_buf(),
                None => break,
            }
        }
    }

    // 2. Walk up from the installer binary's own location.
    if let Ok(exe) = env::current_exe()
        && let Some(mut candidate) = exe.parent().map(|p| p.to_path_buf())
    {
        loop {
            if is_project_root(&candidate) {
                return candidate;
            }
            match candidate.parent() {
                Some(p) => candidate = p.to_path_buf(),
                None => break,
            }
        }
        // Last resort: binary's own directory even if incomplete.
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }

    PathBuf::from(".")
}

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

fn install() {
    println!(
        "=== Installing Helix (built {}) ===",
        env!("BUILD_TIMESTAMP")
    );

    let source_dir = get_source_dir();
    println!("Source directory : {}", source_dir.display());

    // Show which config files are present in the source dir so failures are
    // easy to diagnose.
    for name in [
        "config.toml",
        "system_manifest.md",
        ".env",
        "cert.pem",
        "key.pem",
    ] {
        if source_dir.join(name).exists() {
            println!("  [found] {}", name);
        } else {
            println!(
                "  [missing in source] {} — will use embedded/template",
                name
            );
        }
    }

    // The helix binary must exist before we do anything else.
    let helix_binary = source_dir.join("target/release/helix");
    if !helix_binary.exists() {
        eprintln!(
            "ERROR: target/release/helix not found in {}",
            source_dir.display()
        );
        eprintln!("Build the project first, then re-run:");
        eprintln!("    cargo build --release");
        std::process::exit(1);
    }

    // Stop / remove old service using our privilege-aware helper.
    // This avoids the repeated Polkit "Authentication is required" prompts + timeouts.
    systemctl(&["stop", "helix"]);
    systemctl(&["disable", "helix"]);
    let _ = fs::remove_file("/etc/systemd/system/helix.service");
    let _ = fs::remove_file("/usr/local/bin/helix");

    // Deploy the helix binary.
    fs::copy(&helix_binary, "/usr/local/bin/helix").expect("Failed to copy helix binary");
    println!("Copied Helix binary -> /usr/local/bin/helix");

    // Determine the runtime user and primary directory dynamically.
    // This is the biggest source of "installer ran but service won't start"
    // after the bot → helix rename + moving to different servers.
    let runtime_user = get_runtime_user();
    let primary_runtime_dir = get_primary_runtime_dir(&runtime_user);

    println!("Runtime user        : {}", runtime_user);
    println!("Primary runtime dir : {}", primary_runtime_dir);

    // Create runtime directories.
    // Dual layout kept for compatibility: <primary> is the canonical live
    // location (the service's WorkingDirectory, so main.rs resolves
    // ./config.toml to it) and /etc/helix holds a byte-identical fallback
    // that only matters if the primary copy ever goes missing. Both are
    // written on every install and the verify step checks they match.
    for dir in [&primary_runtime_dir, "/etc/helix"] {
        fs::create_dir_all(dir).unwrap_or_else(|e| eprintln!("WARNING: mkdir {}: {}", dir, e));
    }
    set_ownership(&primary_runtime_dir, &runtime_user, &runtime_user);
    set_ownership("/etc/helix", &runtime_user, &runtime_user);

    // ── Tracked config files — embedded at compile time as fallback ─────────
    // include_str! bakes the file into the binary when compiled on the dev
    // machine, so the installer always has a valid default even on a fresh
    // Linux clone that hasn't been `git pull`-ed yet.
    const DEFAULT_CONFIG: &str = include_str!("../../example.config.toml");
    const DEFAULT_MANIFEST: &str = ""; // system_manifest_root.md not present; falls back to empty template

    deploy_tracked_file(
        "config.toml",
        &source_dir,
        DEFAULT_CONFIG,
        &primary_runtime_dir,
    );
    deploy_tracked_file(
        "system_manifest.md",
        &source_dir,
        DEFAULT_MANIFEST,
        &primary_runtime_dir,
    );

    // ── .env — git-ignored, create template when absent ────────────────────
    let env_src = source_dir.join(".env");
    if env_src.exists() {
        safe_copy_to_both(".env", &env_src, &primary_runtime_dir);
    } else {
        println!("No .env in source — writing template");
        let template = concat!(
            "# Helix environment variables\n",
            "# Fill in real values before starting the service.\n",
            "\n",
            "GEMINI_API_KEY=your_gemini_api_key_here\n",
            "GEMINI_MODEL=gemini-2.0-flash\n",
            "\n",
            "# Optional Ollama overrides\n",
            "# OLLAMA_URL=http://localhost:11434\n",
            "# OLLAMA_MODEL=qwen3.5:0.8b\n",
            "# OLLAMA_PRELOAD=true\n",
            "# OLLAMA_KEEP_ALIVE_SECS=240\n",
        );
        safe_write_to_both(".env", template.as_bytes(), &primary_runtime_dir);
        println!(
            "  !! Edit {}/.env — add your real API keys before starting.",
            primary_runtime_dir
        );
    }

    // ── TLS certificates — generate self-signed when absent ────────────────
    let cert_src = source_dir.join("cert.pem");
    let key_src = source_dir.join("key.pem");
    if cert_src.exists() && key_src.exists() {
        safe_copy_to_both("cert.pem", &cert_src, &primary_runtime_dir);
        safe_copy_to_both("key.pem", &key_src, &primary_runtime_dir);
    } else {
        println!("TLS certs not found in source — generating self-signed cert...");
        generate_self_signed_certs(&source_dir, &primary_runtime_dir);
    }

    // ── Log files — always reset on install ────────────────────────────────
    let log_primary_dir = format!("{}/logs", primary_runtime_dir);
    let log_secondary_dir = "/etc/helix/logs".to_string();

    for dir in [&log_primary_dir, &log_secondary_dir] {
        fs::create_dir_all(dir).ok();
    }
    set_ownership(&log_primary_dir, &runtime_user, &runtime_user);
    set_ownership(&log_secondary_dir, &runtime_user, &runtime_user);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let log_header = format!(
        "[INIT] Log created by AgentOS installer at unix timestamp {}\n",
        now
    );

    for filename in [
        "chat_log.md",
        "error_log.md",
        "bus_log.md",
        "hartbeat_log.md",
    ] {
        let primary_log = format!("{}/{}", log_primary_dir, filename);
        let secondary_log = format!("{}/{}", log_secondary_dir, filename);
        if let Err(e) = fs::write(&primary_log, &log_header) {
            eprintln!("WARNING: could not write {}: {}", primary_log, e);
        }
        if let Err(e) = fs::write(&secondary_log, &log_header) {
            eprintln!("WARNING: could not write {}: {}", secondary_log, e);
        }
        println!("Created log: {}", primary_log);
    }

    // ── chat-mcp companion (task 295) ─────────────────────────────────────
    // Installs/updates chat-mcp (binary + config + [[mcp.servers]] chat
    // block) so Helix can chat through the hub. Runs after config.toml is
    // deployed (the block edit needs it) and before the service starts (so
    // the first start picks the chat server up). The hook module never
    // touches the task-262 include_str! paths: it takes plain paths and
    // edits only the live config file. A failure here warns and continues
    // — chat-mcp is an optional companion, and its source may be
    // unavailable (no git/cargo/network). The hook never writes a token:
    // the operator adds the existing helix token on the machine.
    match chat_mcp_install::install_chat_mcp(&runtime_user, &primary_runtime_dir) {
        Ok(report) => {
            println!(
                "chat-mcp: binary installed: {}, config {:?}, chat block appended: {}",
                report.binary_installed, report.config, report.block_appended
            );
            // The installer runs as root; the runtime user must own the
            // files it will use (binary + config dir).
            set_ownership(
                &report.layout.bin_path.to_string_lossy(),
                &runtime_user,
                &runtime_user,
            );
            set_ownership(
                &report.layout.config_dir.to_string_lossy(),
                &runtime_user,
                &runtime_user,
            );
        }
        Err(e) => eprintln!(
            "WARNING: chat-mcp step failed: {} — continuing without it.",
            e
        ),
    }

    // ── mini-browser deps (tasks 350/360) ─────────────────────────────────
    // Checks for Firefox and installs it from the Mozilla APT repo when
    // missing, a snap, or below 141; ensures the [browser] section exists
    // in the live config (fail-closed: enabled=false); creates the profile
    // + geckodriver-cache dirs. Runs after config.toml is deployed (the
    // section edit needs it) and before the service starts (so the first
    // start can pick the browser up). This runs inside the same privileged
    // (sudo re-exec) section as the chat-mcp hook — the installer already
    // asked for the password, so there is no separate privilege step.
    // A failure here warns and continues — Helix works without the browser,
    // and the browser tool reports "browser unavailable" at runtime until
    // Firefox is present. The hook never touches John's personal Firefox
    // profile (the task-353 Sync copy is his step, not the installer's).
    match browser_install::install_browser_deps(&runtime_user, &primary_runtime_dir) {
        Ok(report) => {
            println!(
                "browser: firefox {:?}, installed: {}, repo added: {}, [browser] section appended: {}, config: {}",
                report.firefox_status,
                report.firefox_installed,
                report.repo_added,
                report.browser_section_appended,
                report.layout.helix_config_path.display()
            );
            // The installer runs as root; the runtime user must own the
            // dirs it will use (profile + geckodriver manager cache).
            for dir in &report.dirs_to_own {
                set_ownership(&dir.to_string_lossy(), &runtime_user, &runtime_user);
            }
        }
        Err(e) => eprintln!(
            "WARNING: browser step failed: {} — continuing without it.",
            e
        ),
    }

    // Task 486: chat-mcp/browser hooks edit ONLY primary config, which
    // diverged copies Dec 27. Sync primary -> /etc, then give both to
    // runtime user 0600 (root-owned 0600 locked cobble out: cp denied).
    sync_primary_config(&primary_runtime_dir);
    fix_config_ownership(&primary_runtime_dir, &runtime_user);

    // ── systemd service ─────────────────────────────────────────────────────
    // Prefer the service file from the source tree if present (more up-to-date).
    let service_src = source_dir.join("helix.service");
    let service_content = if service_src.exists() {
        match fs::read_to_string(&service_src) {
            Ok(s) => {
                println!("Using helix.service from source tree");
                s
            }
            Err(_) => create_default_service(),
        }
    } else {
        println!("Using built-in default service definition");
        create_default_service()
    };

    if let Err(e) = fs::write("/etc/systemd/system/helix.service", &service_content) {
        eprintln!("WARNING: could not write service file: {}", e);
    } else {
        println!("Created /etc/systemd/system/helix.service");
    }

    systemctl(&["daemon-reload"]);
    systemctl(&["enable", "helix"]);
    systemctl(&["start", "helix"]);

    verify_installation(&primary_runtime_dir);
    println!("\nInstallation complete!");
}

// ---------------------------------------------------------------------------
// File helpers  — NO pre-delete; overwrite in place (with backup)
// ---------------------------------------------------------------------------

/// True when `path` is a regular file with at least one byte. Task 484:
/// an empty config is never a valid deploy source and must never replace
/// a nonempty live copy (Dec 27 2026: a zeroed primary config was copied
/// over the good /etc/helix copy, twice).
fn nonempty_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Atomically replace `dest` with `data`: write a sibling temp file,
/// fsync, then rename over `dest`. A crash mid-write leaves the old
/// file intact instead of a truncated/zeroed one.
fn atomic_write(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp_name = format!("{}.tmp-{}", dest.display(), std::process::id());
    let tmp = Path::new(&tmp_name);
    let result = (|| {
        let mut f = fs::File::create(tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Back up `dest` to `<dest>.bak-<unix-epoch>` before it gets overwritten.
/// Returns false when a nonempty `dest` could not be backed up — the
/// caller must then refuse the overwrite (fail closed, task 484).
/// Missing/empty `dest` needs no backup. The backup itself is written
/// atomically and size-verified, so a `.bak-*` is never a zeroed copy
/// of a good file. Old backups are pruned (task 398 / M8).
fn backup_existing(dest: &Path) -> bool {
    if !nonempty_file(dest) {
        return true;
    }
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup_name = format!("{}.bak-{}", dest.display(), epoch);
    let backup = Path::new(&backup_name);
    let copied = fs::read(dest).and_then(|bytes| {
        let len = bytes.len() as u64;
        atomic_write(backup, &bytes)?;
        if fs::metadata(backup).map(|m| m.len()).unwrap_or(0) == len {
            Ok(())
        } else {
            Err(std::io::Error::other("backup size mismatch"))
        }
    });
    match copied {
        Ok(()) => {
            println!("Backed up {} -> {}", dest.display(), backup.display());
            prune_backups(dest);
            true
        }
        Err(e) => {
            eprintln!(
                "WARNING: could not back up {}: {} — refusing to overwrite it",
                dest.display(),
                e
            );
            false
        }
    }
}

/// Keep the newest `MAX_BACKUPS` `<dest>.bak-*` files and delete the rest
/// (task 398 / M8). The epoch suffix sorts chronologically, so the newest
/// are the lexicographically largest names. Best-effort: a failed delete
/// only warns.
const MAX_BACKUPS: usize = 3;

fn prune_backups(dest: &Path) {
    let Some(parent) = dest.parent() else {
        return;
    };
    let Some(file_name) = dest.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let prefix = format!("{}.bak-", file_name);
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let mut backups: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with(&prefix))
                .unwrap_or(false)
        })
        .collect();
    backups.sort();
    // Task 484: zero-byte backups are worthless and must not push a good
    // backup out of the retention window — drop them, keep newest
    // MAX_BACKUPS nonempty ones.
    let (empty, mut good): (Vec<_>, Vec<_>) = backups.into_iter().partition(|p| !nonempty_file(p));
    for old in &empty {
        let _ = fs::remove_file(old);
    }
    if good.len() <= MAX_BACKUPS {
        return;
    }
    let excess = good.len() - MAX_BACKUPS;
    for old in good.drain(..excess) {
        if let Err(e) = fs::remove_file(&old) {
            eprintln!(
                "WARNING: could not prune old backup {}: {}",
                old.display(),
                e
            );
        }
    }
}

/// True for files that hold secrets (`.env` API keys, the TLS private
/// key). These are written with mode 0600 (task 398 / M8) instead of the
/// process umask — the installer runs as root, so the default umask
/// would leave them world-readable.
fn is_secret_file(name: &str) -> bool {
    // config.toml holds API keys/tokens too (task 484).
    name == ".env" || name == "key.pem" || name == "config.toml"
}

/// Restrict a just-written secret file to owner-only access (Unix).
/// No-op on non-Unix (Windows ACLs are out of scope here) and
/// best-effort: a failure only warns, it never fails the install.
#[cfg(unix)]
fn set_secret_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        eprintln!("WARNING: could not set 0600 on {}: {}", path.display(), e);
    }
}

/// Deploy `data` as <dir>/<name> in both runtime dirs (task 484 guard).
///
/// - Nonempty `data`: atomic write to both, after a verified backup of
///   any nonempty destination; a failed backup refuses that overwrite.
/// - Empty `data` (zeroed source file, empty embedded default): NEVER
///   overwrites a nonempty destination. If exactly one side still has
///   a nonempty copy, that copy restores the empty/missing side — the
///   Dec 27 failure was a zeroed primary being copied over the good
///   /etc/helix config. If both sides are nonempty they are left
///   untouched (divergence is verify_installation's job to report).
/// - Empty `data` and no nonempty copy anywhere: create the empty
///   file only where missing (fresh-install manifest placeholder).
fn deploy_to_dirs(name: &str, data: &[u8], dirs: [&Path; 2]) {
    let dests = [dirs[0].join(name), dirs[1].join(name)];
    if data.is_empty() {
        let good: Vec<&PathBuf> = dests.iter().filter(|d| nonempty_file(d)).collect();
        if good.is_empty() {
            for dest in &dests {
                if !dest.exists() {
                    match atomic_write(dest, data) {
                        Ok(()) => println!("Wrote {} -> {}", name, dest.display()),
                        Err(e) => {
                            eprintln!("WARNING: failed to write {}: {}", dest.display(), e)
                        }
                    }
                }
            }
            return;
        }
        eprintln!(
            "WARNING: {} deploy source is EMPTY — preserving existing nonempty copy/copies, not overwriting",
            name
        );
        if good.len() == 1
            && let Ok(bytes) = fs::read(good[0])
        {
            for dest in &dests {
                if !nonempty_file(dest) {
                    match atomic_write(dest, &bytes) {
                        Ok(()) => println!(
                            "Restored {} -> {} from surviving copy {}",
                            name,
                            dest.display(),
                            good[0].display()
                        ),
                        Err(e) => {
                            eprintln!("WARNING: failed to restore {}: {}", dest.display(), e)
                        }
                    }
                    if is_secret_file(name) {
                        #[cfg(unix)]
                        set_secret_mode(dest);
                    }
                }
            }
        }
        return;
    }
    for dest in &dests {
        if fs::read(dest).map(|b| b == data).unwrap_or(false) {
            println!("Skipped {} (already in place at {})", name, dest.display());
            continue;
        }
        if !backup_existing(dest) {
            continue;
        }
        match atomic_write(dest, data) {
            Ok(()) => {
                println!("Wrote {} -> {}", name, dest.display());
                if is_secret_file(name) {
                    #[cfg(unix)]
                    set_secret_mode(dest);
                }
            }
            Err(e) => eprintln!("WARNING: failed to write {}: {}", dest.display(), e),
        }
    }
}

/// Copy `src` to <primary_runtime_dir>/<name> and /etc/helix/<name>,
/// under the task 484 empty-source guard (see `deploy_to_dirs`).
/// Policy: <primary_runtime_dir>/<name> is the canonical live copy;
/// /etc/helix/<name> is the byte-identical fallback.
fn safe_copy_to_both(name: &str, src: &Path, primary_runtime_dir: &str) {
    let data = fs::read(src).unwrap_or_default();
    deploy_to_dirs(
        name,
        &data,
        [Path::new(primary_runtime_dir), Path::new("/etc/helix")],
    );
}

/// Write `data` to <primary>/<name> and /etc/helix/<name>, under the
/// task 484 empty-source guard (see `deploy_to_dirs`).
fn safe_write_to_both(name: &str, data: &[u8], primary_runtime_dir: &str) {
    deploy_to_dirs(
        name,
        data,
        [Path::new(primary_runtime_dir), Path::new("/etc/helix")],
    );
}

/// Newest nonempty `<name>.bak-*` in either runtime dir (task 486).
/// Dec 27 second install: both live copies empty/default, only a
/// .bak-* survivor held real config; embedded default must not win.
fn newest_nonempty_backup(name: &str, dirs: [&Path; 2]) -> Option<PathBuf> {
    let prefix = format!("{}.bak-", name);
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if let Ok(entries) = fs::read_dir(dir) {
            found.extend(entries.flatten().map(|e| e.path()).filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with(&prefix))
                    .unwrap_or(false)
                    && nonempty_file(p)
            }));
        }
    }
    found.sort();
    found.pop()
}

/// Sync primary config to /etc after hooks edited primary only (486).
fn sync_primary_config(primary_runtime_dir: &str) {
    sync_config_dirs(Path::new(primary_runtime_dir), Path::new("/etc/helix"));
}
fn sync_config_dirs(primary: &Path, etc: &Path) {
    let src = primary.join("config.toml");
    if !nonempty_file(&src) {
        eprintln!("WARNING: primary config empty/missing — not syncing to /etc");
        return;
    }
    if let Ok(bytes) = fs::read(&src) {
        let dest = etc.join("config.toml");
        if fs::read(&dest).map(|b| b != bytes).unwrap_or(true) && backup_existing(&dest) {
            match atomic_write(&dest, &bytes) {
                Ok(()) => {
                    println!("Synced config.toml -> {}", dest.display());
                    #[cfg(unix)]
                    set_secret_mode(&dest);
                }
                Err(e) => eprintln!("WARNING: config sync failed: {}", e),
            }
        }
    }
}

/// Both config copies owned by runtime user, mode 0600 (task 486).
fn fix_config_ownership(primary_runtime_dir: &str, runtime_user: &str) {
    for p in [
        format!("{}/config.toml", primary_runtime_dir),
        "/etc/helix/config.toml".to_string(),
    ] {
        set_ownership(&p, runtime_user, runtime_user);
        #[cfg(unix)]
        set_secret_mode(Path::new(&p));
    }
}

/// Deploy a tracked config file. A nonempty live copy in `source_dir`
/// wins; a missing OR EMPTY source falls back to the embedded default
/// (task 484 — an empty source config must not deploy as empty), and
/// `deploy_to_dirs` still refuses to clobber a nonempty destination
/// with empty data.
fn deploy_tracked_file(name: &str, source_dir: &Path, embedded: &str, primary_runtime_dir: &str) {
    let src = source_dir.join(name);
    if nonempty_file(&src) {
        safe_copy_to_both(name, &src, primary_runtime_dir);
    } else if nonempty_file(&Path::new(primary_runtime_dir).join(name))
        || nonempty_file(&Path::new("/etc/helix").join(name))
    {
        // A live copy survives somewhere: preserve/restore it rather
        // than replacing real settings with the embedded example.
        eprintln!(
            "WARNING: {} source missing/empty but a live copy exists — preserving it",
            name
        );
        safe_write_to_both(name, &[], primary_runtime_dir);
    } else if let Some(backup) = newest_nonempty_backup(
        name,
        [Path::new(primary_runtime_dir), Path::new("/etc/helix")],
    ) {
        eprintln!(
            "WARNING: {} live copies empty/missing — restoring newest backup {}",
            name,
            backup.display()
        );
        if let Ok(bytes) = fs::read(&backup) {
            safe_write_to_both(name, &bytes, primary_runtime_dir);
        }
    } else {
        if src.exists() {
            eprintln!(
                "WARNING: {} in source dir is EMPTY — deploying embedded default instead",
                name
            );
        } else {
            println!("{} — deploying embedded default", name);
        }
        safe_write_to_both(name, embedded.as_bytes(), primary_runtime_dir);
        println!(
            "  !! Review {}/{} and update any environment-specific settings.",
            primary_runtime_dir, name
        );
    }
}

/// Run `chown <user>:<group> <path>` so that the runtime user can write files
/// there directly (e.g. via SFTP).
fn set_ownership(path: &str, user: &str, group: &str) {
    let owner = format!("{}:{}", user, group);
    match Command::new("chown").args(["-R", &owner, path]).status() {
        Ok(s) if s.success() => {}
        Ok(_) | Err(_) => eprintln!("WARNING: could not chown {} to {}", path, owner),
    }
}

// ---------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------

fn generate_self_signed_certs(source_dir: &Path, primary_runtime_dir: &str) {
    // Private temp dir (task 398 / M8): the old fixed /tmp/helix_*.pem
    // paths are world-readable by default and collide across installs.
    // A per-process dir with mode 0700 holds the key while it exists,
    // and is removed when this function returns (both branches).
    let tmp_dir = std::env::temp_dir().join(format!("helix-install-{}", std::process::id()));
    if let Err(e) = fs::create_dir_all(&tmp_dir) {
        eprintln!(
            "WARNING: could not create temp dir {}: {} — writing placeholder cert files.",
            tmp_dir.display(),
            e
        );
        let placeholder = b"# Placeholder - replace with a real TLS certificate\n";
        safe_write_to_both("cert.pem", placeholder, primary_runtime_dir);
        safe_write_to_both("key.pem", placeholder, primary_runtime_dir);
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_dir, fs::Permissions::from_mode(0o700));
    }
    let tmp_cert = tmp_dir.join("helix_cert.pem");
    let tmp_key = tmp_dir.join("helix_key.pem");

    let status = Command::new("openssl")
        .arg("req")
        .arg("-x509")
        .arg("-newkey")
        .arg("rsa:2048")
        .arg("-keyout")
        .arg(&tmp_key)
        .arg("-out")
        .arg(&tmp_cert)
        .arg("-days")
        .arg("3650")
        .arg("-nodes")
        .arg("-subj")
        .arg("/CN=localhost/O=AgentOS/C=US")
        .status();

    match status {
        Ok(s) if s.success() => {
            safe_copy_to_both("cert.pem", &tmp_cert, primary_runtime_dir);
            safe_copy_to_both("key.pem", &tmp_key, primary_runtime_dir);
            // Save back so future installs can copy instead of regenerating.
            let _ = fs::copy(&tmp_cert, source_dir.join("cert.pem"));
            let _ = fs::copy(&tmp_key, source_dir.join("key.pem"));
            println!("Self-signed TLS certificate generated (valid 10 years).");
            println!("  Replace with a real cert when deploying publicly.");
        }
        _ => {
            eprintln!("WARNING: openssl not found or failed — writing placeholder cert files.");
            eprintln!("  Generate certs manually with:");
            eprintln!("    openssl req -x509 -newkey rsa:2048 -keyout key.pem -out cert.pem \\");
            eprintln!("      -days 3650 -nodes -subj '/CN=localhost'");
            eprintln!("  Then re-run the installer.");
            let placeholder = b"# Placeholder - replace with a real TLS certificate\n";
            safe_write_to_both("cert.pem", placeholder, primary_runtime_dir);
            safe_write_to_both("key.pem", placeholder, primary_runtime_dir);
        }
    }
    // Best-effort cleanup of the private temp dir (both branches).
    let _ = fs::remove_dir_all(&tmp_dir);
}

// ---------------------------------------------------------------------------
// Uninstall
// ---------------------------------------------------------------------------

fn uninstall() {
    println!("=== Uninstalling Helix ===");

    // Use privilege-aware helper (we are already root because of the early sudo re-exec).
    systemctl(&["stop", "helix"]);
    systemctl(&["disable", "helix"]);

    let _ = fs::remove_file("/etc/systemd/system/helix.service");
    let _ = fs::remove_file("/usr/local/bin/helix");

    // Config and logs are intentionally kept (in the primary dir chosen by helix.service).
    systemctl(&["daemon-reload"]);

    println!("Helix uninstalled. Config and logs preserved.");
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

fn verify_installation(primary_runtime_dir: &str) {
    println!("\n=== Verifying installation ===");
    let mut all_good = true;

    check_path("/usr/local/bin/helix", true, &mut all_good);

    // Tracked config files — required. config.toml must also be
    // NONEMPTY (task 484): a zero-byte config silently defaults the
    // web UI to localhost and drops every backend/key.
    for f in ["config.toml", "system_manifest.md"] {
        check_path(
            &format!("{}/{}", primary_runtime_dir, f),
            true,
            &mut all_good,
        );
        check_path(&format!("/etc/helix/{}", f), true, &mut all_good);
    }
    for p in [
        format!("{}/config.toml", primary_runtime_dir),
        "/etc/helix/config.toml".to_string(),
    ] {
        if !nonempty_file(Path::new(&p)) {
            eprintln!("✗ {} is EMPTY — restore from a .bak-* copy", p);
            all_good = false;
        }
    }

    // Dual-deploy coherence: the two copies of each tracked config must be
    // byte-identical. If they ever diverge (e.g. a hand-edit touched only one
    // side), the primary wins at runtime and the /etc/helix copy is silently
    // stale — so say so loudly here instead.
    for f in ["config.toml", "system_manifest.md"] {
        let primary = format!("{}/{}", primary_runtime_dir, f);
        let secondary = format!("/etc/helix/{}", f);
        match (fs::read(&primary), fs::read(&secondary)) {
            (Ok(a), Ok(b)) if a == b => println!("✓ {} matches {}", primary, secondary),
            (Ok(_), Ok(_)) => {
                eprintln!(
                    "✗ DIVERGENCE: {} and {} differ — the primary copy wins at runtime; reconcile or reinstall",
                    primary, secondary
                );
                all_good = false;
            }
            _ => eprintln!(
                "✗ Could not compare {} and {} (one is missing — see above)",
                primary, secondary
            ),
        }
    }

    // User-edited files — present but may contain placeholder values.
    for f in [".env", "cert.pem", "key.pem"] {
        let primary = format!("{}/{}", primary_runtime_dir, f);
        let secondary = format!("/etc/helix/{}", f);
        print_check(&primary, Path::new(&primary).exists());
        print_check(&secondary, Path::new(&secondary).exists());
    }

    // Logs
    for filename in [
        "chat_log.md",
        "error_log.md",
        "bus_log.md",
        "hartbeat_log.md",
    ] {
        check_path(
            &format!("{}/logs/{}", primary_runtime_dir, filename),
            true,
            &mut all_good,
        );
        check_path(
            &format!("/etc/helix/logs/{}", filename),
            true,
            &mut all_good,
        );
    }

    if all_good {
        println!("\n✓ All required files verified.");
    } else {
        eprintln!("\n✗ Some required files are missing — see above.");
    }
}

fn check_path(path: &str, required: bool, all_good: &mut bool) {
    if Path::new(path).exists() {
        println!("✓ {} exists", path);
    } else {
        eprintln!("✗ {} MISSING", path);
        if required {
            *all_good = false;
        }
    }
}

fn print_check(path: &str, exists: bool) {
    if exists {
        println!("✓ {} exists", path);
    } else {
        eprintln!("✗ {} MISSING", path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "helix-installer-guard-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&root);
        let a = root.join("primary");
        let b = root.join("etc");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        (a, b)
    }

    #[test]
    fn empty_source_restores_primary_from_surviving_copy() {
        // Dec 27 2026: primary zeroed, /etc copy good. Empty deploy
        // must restore primary and leave /etc untouched.
        let (a, b) = dirs("restore");
        fs::write(a.join("config.toml"), b"").unwrap();
        fs::write(b.join("config.toml"), b"[web]\nbind = \"0.0.0.0\"\n").unwrap();
        deploy_to_dirs("config.toml", b"", [&a, &b]);
        assert_eq!(
            fs::read(a.join("config.toml")).unwrap(),
            b"[web]\nbind = \"0.0.0.0\"\n"
        );
        assert_eq!(
            fs::read(b.join("config.toml")).unwrap(),
            b"[web]\nbind = \"0.0.0.0\"\n"
        );
    }

    #[test]
    fn empty_source_never_clobbers_nonempty_both() {
        let (a, b) = dirs("preserve");
        fs::write(a.join("config.toml"), b"primary").unwrap();
        fs::write(b.join("config.toml"), b"etc-copy").unwrap();
        deploy_to_dirs("config.toml", b"", [&a, &b]);
        assert_eq!(fs::read(a.join("config.toml")).unwrap(), b"primary");
        assert_eq!(fs::read(b.join("config.toml")).unwrap(), b"etc-copy");
    }

    #[test]
    fn nonempty_deploy_updates_both_with_nonempty_backup() {
        let (a, b) = dirs("update");
        fs::write(a.join("config.toml"), b"old-primary").unwrap();
        fs::write(b.join("config.toml"), b"old-etc").unwrap();
        deploy_to_dirs("config.toml", b"new-config", [&a, &b]);
        assert_eq!(fs::read(a.join("config.toml")).unwrap(), b"new-config");
        assert_eq!(fs::read(b.join("config.toml")).unwrap(), b"new-config");
        for dir in [&a, &b] {
            let backups: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.contains(".bak-"))
                        .unwrap_or(false)
                })
                .collect();
            assert_eq!(backups.len(), 1, "one backup in {}", dir.display());
            assert!(nonempty_file(&backups[0]), "backup must not be zeroed");
        }
    }

    #[test]
    fn fresh_install_creates_both_and_no_temp_leftovers() {
        let (a, b) = dirs("fresh");
        deploy_to_dirs("config.toml", b"[helix]\n", [&a, &b]);
        assert!(nonempty_file(&a.join("config.toml")));
        assert!(nonempty_file(&b.join("config.toml")));
        for dir in [&a, &b] {
            for e in fs::read_dir(dir).unwrap().flatten() {
                assert!(
                    !e.file_name().to_string_lossy().contains(".tmp-"),
                    "temp leftover {}",
                    e.path().display()
                );
            }
        }
    }

    #[test]
    fn newest_backup_ignores_empty_and_picks_latest() {
        let (a, b) = dirs("bakpick");
        fs::write(b.join("config.toml.bak-100"), b"old").unwrap();
        fs::write(b.join("config.toml.bak-200"), b"").unwrap();
        fs::write(a.join("config.toml.bak-150"), b"newest-good").unwrap();
        let picked = newest_nonempty_backup("config.toml", [&a, &b]).unwrap();
        assert_eq!(fs::read(picked).unwrap(), b"newest-good");
    }

    #[test]
    fn sync_config_dirs_copies_primary_to_etc() {
        let (a, b) = dirs("sync");
        fs::write(a.join("config.toml"), b"primary-plus-chat-block").unwrap();
        fs::write(b.join("config.toml"), b"stale-etc").unwrap();
        sync_config_dirs(&a, &b);
        assert_eq!(
            fs::read(b.join("config.toml")).unwrap(),
            b"primary-plus-chat-block"
        );
        // empty primary never syncs over etc
        fs::write(a.join("config.toml"), b"").unwrap();
        sync_config_dirs(&a, &b);
        assert_eq!(
            fs::read(b.join("config.toml")).unwrap(),
            b"primary-plus-chat-block"
        );
    }

    #[test]
    fn empty_everywhere_creates_placeholder_only() {
        let (a, b) = dirs("empty");
        deploy_to_dirs("system_manifest.md", b"", [&a, &b]);
        assert!(a.join("system_manifest.md").exists());
        assert!(b.join("system_manifest.md").exists());
    }
}
