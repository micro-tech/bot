//! Process-level sandbox for self-authored skill code (task 368).
//!
//! Decision (368.1, see `docs/sandbox-design.md`): process-level
//! isolation NOW, WASM as the documented target architecture. No WASM
//! runtime is in the offline cargo registry cache and self-authored
//! skills are Rust source, so a WASM host would need a whole `wasm32`
//! build pipeline first; the process sandbox is enforceable and testable
//! now with `std` + `libc`.
//!
//! What it enforces: argv-only spawn (no shell), a fresh temp cwd
//! (removed afterwards), a scrubbed environment (`PATH` only, plus an
//! explicit caller allowlist), resource limits on Unix (`RLIMIT_CPU` /
//! `RLIMIT_AS` / `RLIMIT_NPROC` in `pre_exec`), a wall-clock timeout
//! with a process-group SIGKILL, per-stream output caps, stdin JSON in /
//! stdout JSON out (`run_skill_json`), and no Helix tool bridge inside
//! (plain process: no bus, no MCP, no Helix env; `Command` closes
//! non-stdio fds in the child).
//!
//! What it does NOT enforce — read this before trusting it: a child
//! running as the same UID can still read files by absolute path and
//! can still open network sockets (no net namespace, no seccomp, no UID
//! separation — all need privileges Helix does not have as unprivileged
//! `cobble`). This sandbox protects against buggy / runaway skills,
//! NOT a determined malicious local actor. The absolute-path limit is
//! proven by a test, not assumed away
//! (`sandbox_absolute_path_reads_are_not_blocked_documented_limitation`).
//! True no-escape needs WASM or UID separation (the documented target).
//!
//! Building the sandbox does NOT enable self-deployment: the review
//! gate (`src/self_improve/review.rs`) still requires John's merge tap.
//! Enabling self-deployment is a separate decision for John.
//!
//! Mechanics are borrowed from the chat-command executor
//! (`src/chat_command/executor.rs`): process groups, kill-tree, timeout,
//! output caps, drain threads with a bounded join grace. The drain /
//! kill helpers are reused from there, not duplicated.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Default wall-clock budget for a sandboxed skill run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default CPU-time budget (Unix `RLIMIT_CPU`, seconds).
pub const DEFAULT_MAX_CPU_SECS: u64 = 10;
/// Default address-space budget (Unix `RLIMIT_AS`, bytes): 256 MiB.
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
/// Default process-count budget (Unix `RLIMIT_NPROC`).
pub const DEFAULT_MAX_PROCESSES: u64 = 64;
/// Default per-stream output cap (bytes): 64 KiB.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// The only `PATH` a sandboxed child ever sees. Deliberately minimal
/// and fixed: the child resolves helpers from the system dirs only.
pub const SANDBOX_PATH: &str = "/usr/bin:/bin";

/// Knobs for one sandboxed run. All defaults are the conservative
/// values above; callers tighten them per skill, never loosen them
/// past what the skill needs.
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Wall-clock budget; on expiry the process group is killed.
    pub timeout: Duration,
    /// CPU-time budget in seconds (Unix `RLIMIT_CPU`; ignored elsewhere).
    pub max_cpu_secs: u64,
    /// Address-space budget in bytes (Unix `RLIMIT_AS`; ignored elsewhere).
    pub max_memory_bytes: u64,
    /// Process-count budget (Unix `RLIMIT_NPROC`; ignored elsewhere).
    pub max_processes: u64,
    /// Per-stream stdout/stderr cap in bytes; excess is dropped + flagged.
    pub max_output_bytes: usize,
    /// Extra environment variable NAMES passed through from the parent.
    /// Default empty. Allowlists are the caller's responsibility:
    /// allowlisting a secret-bearing variable defeats the scrub.
    pub env_allow: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_cpu_secs: DEFAULT_MAX_CPU_SECS,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_processes: DEFAULT_MAX_PROCESSES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            env_allow: Vec::new(),
        }
    }
}

/// What a sandboxed run produced. `exit_code` is `None` when the child
/// died by signal (see `signal` on Unix) or was killed on timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxOutcome {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: u128,
}

/// A fresh temp working directory for one sandboxed run, removed on
/// drop (best-effort). Hand-rolled: `tempfile` is only a transitive
/// dependency, and the repo does not add a direct dep for 30 lines.
struct SandboxWorkDir {
    path: PathBuf,
}

static WORK_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

impl SandboxWorkDir {
    fn new() -> std::io::Result<Self> {
        let n = WORK_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("helix-sandbox-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for SandboxWorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Run `argv` (program + args, no shell) inside the sandbox, feeding
/// `stdin_json` on stdin. Returns the outcome, or an `Err` string when
/// the run could not start / the input could not be delivered.
/// The child runs with a scrubbed env, a fresh temp cwd, Unix rlimits,
/// a wall-clock timeout with a process-group kill, and capped output.
/// See the module docs for what this does NOT block.
pub fn run_sandboxed(
    argv: &[String],
    stdin_json: &str,
    config: &SandboxConfig,
) -> Result<SandboxOutcome, String> {
    let program = argv
        .first()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "sandbox: empty argv (need at least a program)".to_string())?;
    let work_dir =
        SandboxWorkDir::new().map_err(|e| format!("sandbox: cannot create work dir: {e}"))?;
    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(&work_dir.path)
        .env_clear()
        .env("PATH", SANDBOX_PATH);
    for name in &config.env_allow {
        if let Ok(value) = std::env::var(name) {
            cmd.env(name, value);
        }
    }

    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        let max_cpu_secs = config.max_cpu_secs;
        let max_memory_bytes = config.max_memory_bytes;
        let max_processes = config.max_processes;
        cmd.pre_exec(move || {
            // New process group: on timeout we SIGKILL the group, not
            // just the child, so backgrounded grandchildren die too
            // (same shape as the chat-command executor).
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Resource limits: a failure here fails the spawn (fail
            // closed) rather than running unlimited.
            let set = |resource: libc::__rlimit_resource_t, value: u64| -> std::io::Result<()> {
                let rlim = libc::rlimit {
                    rlim_cur: value as libc::rlim_t,
                    rlim_max: value as libc::rlim_t,
                };
                if libc::setrlimit(resource, &rlim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            };
            set(libc::RLIMIT_CPU, max_cpu_secs)?;
            set(libc::RLIMIT_AS, max_memory_bytes)?;
            set(libc::RLIMIT_NPROC, max_processes)?;
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("sandbox: spawn failed for '{}': {e}", argv[0]))?;
    #[cfg(unix)]
    let pid = child.id();

    // Stdin writer thread: a child that never reads stdin must not
    // deadlock the run — the write happens off the wait loop, and the
    // thread is joined after the child exits (a blocked write ends
    // when the child dies and the pipe breaks).
    let stdin_bytes = stdin_json.as_bytes().to_vec();
    let mut stdin_pipe = child.stdin.take();
    let stdin_handle = std::thread::spawn(move || {
        if let Some(mut pipe) = stdin_pipe.take() {
            let _ = pipe.write_all(&stdin_bytes);
            let _ = pipe.flush();
        }
    });
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    // Copy the cap out: the drain threads are 'static, the config
    // reference is not.
    let max_output_bytes = config.max_output_bytes;
    let out_handle = std::thread::spawn(move || {
        out_pipe
            .as_mut()
            .map(|p| crate::chat_command::executor::drain_capped(p, max_output_bytes))
            .unwrap_or_default()
    });
    let err_handle = std::thread::spawn(move || {
        err_pipe
            .as_mut()
            .map(|p| crate::chat_command::executor::drain_capped(p, max_output_bytes))
            .unwrap_or_default()
    });

    let mut timed_out = false;
    let status;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => {
                if started.elapsed() >= config.timeout {
                    timed_out = true;
                    #[cfg(unix)]
                    crate::chat_command::executor::kill_tree(pid);
                    #[cfg(not(unix))]
                    let _ = child.kill();
                    // Reap: closes the pipes so the drain threads see EOF.
                    status = child.wait().ok();
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("sandbox: wait failed: {e}")),
        }
    }

    // Bounded joins (same grace shape as the executor): a background
    // child that escaped the group kill holds a pipe open, and an
    // unbounded join would hang the caller forever.
    let (stdout_bytes, stdout_truncated, stdout_abandoned) =
        crate::chat_command::executor::join_drain(out_handle);
    let (stderr_bytes, stderr_truncated, stderr_abandoned) =
        crate::chat_command::executor::join_drain(err_handle);
    // Bounded join for the stdin writer (same grace shape as the
    // executor's drain join): a background child that escaped the group
    // kill can hold the stdin pipe open; give the writer 2 s after the
    // child exits, then detach it rather than hang the caller.
    let stdin_deadline = Instant::now() + Duration::from_secs(2);
    while !stdin_handle.is_finished() && Instant::now() < stdin_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(stdin_handle);
    let stdout_truncated = stdout_truncated || stdout_abandoned;
    let stderr_truncated = stderr_truncated || stderr_abandoned;
    Ok(SandboxOutcome {
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        // Killed on timeout: no exit code on any platform. Unix signal
        // death already yields None; Windows TerminateProcess yields a
        // code, so normalize it away to keep the documented contract.
        exit_code: if timed_out {
            None
        } else {
            status.and_then(|s| s.code())
        },
        #[cfg(unix)]
        signal: {
            use std::os::unix::process::ExitStatusExt;
            status.and_then(|s| s.signal())
        },
        #[cfg(not(unix))]
        signal: None,
        timed_out,
        duration_ms: started.elapsed().as_millis(),
        stdout_truncated,
        stderr_truncated,
    })
}

/// Run a self-authored skill inside the sandbox with the JSON contract:
/// `input` serialized to stdin, exit code 0 plus one JSON value on
/// stdout required. Any deviation (timeout, nonzero exit, unparsable
/// stdout) is an `Err` carrying the reason and the stderr excerpt.
/// This is the entry point the evaluator uses for drafted skill code.
pub fn run_skill_json(
    argv: &[String],
    input: &serde_json::Value,
    config: &SandboxConfig,
) -> Result<serde_json::Value, String> {
    let stdin_json = serde_json::to_string(input)
        .map_err(|e| format!("sandbox: cannot serialize skill input: {e}"))?;
    let outcome = run_sandboxed(argv, &stdin_json, config)?;
    if outcome.timed_out {
        return Err(format!(
            "sandbox: skill timed out after {} ms (stderr: {})",
            outcome.duration_ms,
            crate::utils::truncate_str(&outcome.stderr, 200)
        ));
    }
    if outcome.exit_code != Some(0) {
        return Err(format!(
            "sandbox: skill exited with {:?} (signal {:?}; stderr: {})",
            outcome.exit_code,
            outcome.signal,
            crate::utils::truncate_str(&outcome.stderr, 200)
        ));
    }
    serde_json::from_str(&outcome.stdout).map_err(|e| {
        format!(
            "sandbox: skill stdout is not JSON ({e}; stdout: {})",
            crate::utils::truncate_str(&outcome.stdout, 200)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Scope guard: runs cleanup even if the test panics, so probe env
    /// vars never leak into the test process on a failed assertion
    /// (same shape as the `Cleanup` guard in file_tools tests).
    struct Cleanup<F: FnOnce()> {
        f: Option<F>,
    }
    impl<F: FnOnce()> Cleanup<F> {
        fn new(f: F) -> Self {
            Self { f: Some(f) }
        }
    }
    impl<F: FnOnce()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            if let Some(f) = self.f.take() {
                f();
            }
        }
    }

    /// Compile a tiny self-authored skill (Rust source) to an executable
    /// with `rustc` — no cargo project, no deps, ~1 s. The fixture skill
    /// reads stdin to EOF and answers with one JSON object; variants
    /// below exercise the timeout / CPU / memory / fork limits. `rustc`
    /// comes from `RUSTC` when cargo sets it, else from `PATH`.
    /// A compiled fixture skill whose temp dir is removed on drop.
    /// Without this guard every test run leaked one
    /// `helix-sandbox-test-<pid>-<name>` dir (~4.4 MB with the binary)
    /// into the system temp dir forever — on a small tmpfs `/tmp`
    /// (R630, sandbox) repeated runs filled it and later tests failed
    /// with StorageFull / linker bus errors that look like flaky CI.
    struct CompiledSkill {
        exe: PathBuf,
        dir: PathBuf,
    }
    impl std::ops::Deref for CompiledSkill {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.exe
        }
    }
    impl Drop for CompiledSkill {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn compile_skill(name: &str, source: &str) -> CompiledSkill {
        let dir =
            std::env::temp_dir().join(format!("helix-sandbox-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("skill.rs");
        std::fs::write(&src_path, source).unwrap();
        let exe = dir.join(if cfg!(windows) { "skill.exe" } else { "skill" });
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        let status = Command::new(rustc)
            .arg("-O")
            .arg(&src_path)
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("rustc must run (toolchain on PATH)");
        assert!(status.success(), "fixture skill must compile");
        assert!(exe.exists(), "compiled skill binary must exist");
        CompiledSkill { exe, dir }
    }

    fn skill_argv(exe: &Path) -> Vec<String> {
        vec![exe.to_string_lossy().into_owned()]
    }

    /// Fixture skill: reads stdin, reports what it saw. No deps, so the
    /// JSON is built by hand — the values are fixed shapes the tests
    /// assert on, not a general serializer.
    const ECHO_SKILL: &str = r#"
use std::io::Read;
fn main() {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
    // Hand-built JSON: escape backslashes/quotes or a Windows cwd
    // (C:\Users\...) produces invalid JSON escapes.
    let cwd = cwd.replace('\\', "\\\\").replace('"', "\\\"");
    let mut keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
    keys.sort();
    let has_secret = std::env::var("SANDBOX_TEST_SECRET_368").is_ok();
    // The file the harness asks about (argv[1]) is read by absolute path.
    let read_path = std::env::args().nth(1);
    let read_ok = read_path
        .map(|p| std::fs::read_to_string(p).is_ok())
        .unwrap_or(false);
    println!(
        "{{\"result\": 42, \"saw_input\": {}, \"cwd\": \"{}\", \"env_keys\": \"{}\", \"has_secret\": {}, \"read_ok\": {}}}",
        !input.is_empty(),
        cwd,
        keys.join(","),
        has_secret,
        read_ok
    );
}
"#;

    const SPIN_SKILL: &str = r#"
fn main() {
    loop {
        std::hint::spin_loop();
    }
}
"#;

    #[cfg(unix)]
    const HUNGRY_SKILL: &str = r#"
fn main() {
    // Size from argv and two observable writes: without them rustc -O
    // proves the all-zero vec is unobservable and eliminates the
    // allocation entirely (measured: VmSize stayed 4 MB). With them the
    // allocation is real and the RLIMIT_AS cap must refuse it.
    let n: usize = std::env::args().nth(1).unwrap().parse().unwrap();
    let mut v = vec![0u8; n];
    v[0] = 1;
    v[n - 1] = 2;
    println!("allocated {} first={} last={}", v.len(), v[0], v[n - 1]);
}
"#;

    #[cfg(unix)]
    const FORK_SKILL: &str = r#"
fn main() {
    // Fork-bomb shape: spawn sleeps until the kernel refuses.
    // Prints how many got out — the sandbox limit must bound it.
    // Spawned children are reaped before exit so no sleeps outlive
    // the test; the count is captured at the refusal point.
    let mut children = Vec::new();
    let mut spawned = 0;
    for _ in 0..200 {
        match std::process::Command::new("/bin/sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => {
                spawned += 1;
                children.push(child);
            }
            Err(_) => break,
        }
    }
    for mut child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
    println!("{{\"spawned\": {spawned}}}");
}
"#;

    const CHATTY_SKILL: &str = r#"
fn main() {
    let chunk = "x".repeat(8192);
    for _ in 0..128 {
        print!("{chunk}");
    }
}
"#;

    const GARBAGE_SKILL: &str = r#"
fn main() {
    println!("this is not json");
}
"#;

    const FAILING_SKILL: &str = r#"
fn main() {
    println!("{{\"result\": 1}}");
    std::process::exit(3);
}
"#;

    #[test]
    fn sandbox_runs_a_skill_end_to_end() {
        // GIVEN a self-authored skill compiled from source:
        let exe = compile_skill("echo", ECHO_SKILL);
        let _guard = crate::tools::subagent_tool::test_env_lock();
        // (The skill checks for SANDBOX_TEST_SECRET_368 in ITS env;
        // the test never sets it — the scrub is what must hide it.
        // Hold the lock anyway: env-adjacent tests serialize.)
        let argv = skill_argv(&exe);
        // WHEN run inside the sandbox with a JSON task:
        let out = run_skill_json(
            &argv,
            &serde_json::json!({"n": 41}),
            &SandboxConfig::default(),
        )
        .expect("skill must run and answer JSON");
        // THEN the result comes back, stdin arrived, and the run proves
        // the isolation it claims: fresh temp cwd (removed afterwards),
        // env exactly PATH, no secret visible, no nonzero exit:
        assert_eq!(out["result"], 42);
        assert_eq!(out["saw_input"], true);
        assert_eq!(out["env_keys"], "PATH");
        assert_eq!(out["has_secret"], false);
        let cwd = out["cwd"].as_str().expect("cwd is a string");
        assert!(
            cwd.contains("helix-sandbox-"),
            "skill cwd must be the sandbox work dir, got {cwd}"
        );
        assert!(
            !Path::new(cwd).exists(),
            "work dir must be removed after the run"
        );
    }

    #[test]
    fn sandbox_env_allowlist_passes_only_named_vars() {
        let exe = compile_skill("echo-allow", ECHO_SKILL);
        let _tl = crate::tools::subagent_tool::test_env_lock();
        // `set_var` is unsafe in edition 2024 (env mutation is not
        // thread-safe); the test-env lock serializes env-mutating tests.
        unsafe {
            std::env::set_var("SANDBOX_TEST_SECRET_368", "should-stay-hidden");
            std::env::set_var("SANDBOX_ALLOW_ME_368", "let-through");
        }
        let _cleanup = Cleanup::new(|| unsafe {
            std::env::remove_var("SANDBOX_TEST_SECRET_368");
            std::env::remove_var("SANDBOX_ALLOW_ME_368");
        });
        let config = SandboxConfig {
            env_allow: vec!["SANDBOX_ALLOW_ME_368".to_string()],
            ..SandboxConfig::default()
        };
        let out = run_skill_json(&skill_argv(&exe), &serde_json::json!({}), &config)
            .expect("skill must run");
        // THEN the allowlisted var passes, the secret does not:
        assert_eq!(out["env_keys"], "PATH,SANDBOX_ALLOW_ME_368");
        assert_eq!(out["has_secret"], false);
    }

    #[test]
    fn sandbox_kills_a_runaway_skill_on_timeout() {
        let exe = compile_skill("spin", SPIN_SKILL);
        let config = SandboxConfig {
            timeout: Duration::from_secs(2),
            ..SandboxConfig::default()
        };
        let outcome = run_sandboxed(&skill_argv(&exe), "", &config).expect("run starts");
        assert!(outcome.timed_out, "spin loop must hit the timeout");
        assert!(outcome.exit_code.is_none(), "killed child has no exit code");
        assert!(
            outcome.duration_ms < 10_000,
            "timeout must bound the run, took {} ms",
            outcome.duration_ms
        );
        // And the JSON entry point reports it as an error, not a value.
        let err = run_skill_json(&skill_argv(&exe), &serde_json::json!({}), &config)
            .expect_err("timed-out skill must error");
        assert!(err.contains("timed out"), "got: {err}");
    }

    #[test]
    fn sandbox_caps_output() {
        // GIVEN a skill printing 1 MiB of stdout:
        let exe = compile_skill("chatty", CHATTY_SKILL);
        let config = SandboxConfig {
            max_output_bytes: 1024,
            ..SandboxConfig::default()
        };
        // WHEN run:
        let outcome = run_sandboxed(&skill_argv(&exe), "", &config).expect("run starts");
        // THEN stdout is capped at exactly the cap, flagged truncated:
        assert_eq!(outcome.stdout.len(), 1024);
        assert!(outcome.stdout_truncated);
        assert_eq!(outcome.exit_code, Some(0));
    }

    #[test]
    fn sandbox_rejects_empty_argv_and_bad_contracts() {
        let err =
            run_sandboxed(&[], "", &SandboxConfig::default()).expect_err("empty argv must error");
        assert!(err.contains("empty argv"), "got: {err}");
        // Non-JSON stdout is rejected by the JSON entry point.
        let exe = compile_skill("garbage", GARBAGE_SKILL);
        let err = run_skill_json(
            &skill_argv(&exe),
            &serde_json::json!({}),
            &SandboxConfig::default(),
        )
        .expect_err("garbage stdout must error");
        assert!(err.contains("not JSON"), "got: {err}");
        // Nonzero exit is rejected even with valid JSON stdout.
        let exe = compile_skill("failing", FAILING_SKILL);
        let err = run_skill_json(
            &skill_argv(&exe),
            &serde_json::json!({}),
            &SandboxConfig::default(),
        )
        .expect_err("nonzero exit must error");
        assert!(err.contains("exited with"), "got: {err}");
    }

    #[test]
    fn sandbox_absolute_path_reads_are_not_blocked_documented_limitation() {
        // HONEST LIMIT (task 368): the process sandbox does NOT stop a
        // same-UID child reading files by absolute path. This test
        // ASSERTS that gap so no one later claims the sandbox blocks it:
        // if a future WASM/UID sandbox closes the hole, update this test
        // to assert the new guarantee instead of deleting it silently.
        let exe = compile_skill("echo-read", ECHO_SKILL);
        let outside = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(outside.exists(), "fixture outside file must exist");
        let mut argv = skill_argv(&exe);
        argv.push(outside.to_string_lossy().into_owned());
        let out = run_skill_json(&argv, &serde_json::json!({}), &SandboxConfig::default())
            .expect("skill must run");
        assert_eq!(
            out["read_ok"], true,
            "same-UID child CAN read outside files by absolute path — documented, not blocked"
        );
    }

    #[test]
    #[cfg(unix)]
    fn sandbox_cpu_limit_kills_a_busy_skill() {
        // GIVEN a spin loop with a 1 s CPU budget and a 30 s wall clock:
        let exe = compile_skill("spin-cpu", SPIN_SKILL);
        let config = SandboxConfig {
            max_cpu_secs: 1,
            timeout: Duration::from_secs(30),
            ..SandboxConfig::default()
        };
        // WHEN run:
        let outcome = run_sandboxed(&skill_argv(&exe), "", &config).expect("run starts");
        // THEN the kernel kills it on CPU time — NOT the wall-clock
        // timeout (that would take 30 s):
        assert!(!outcome.timed_out, "kernel CPU limit must kill first");
        assert!(
            outcome.duration_ms < 10_000,
            "CPU kill must be fast, took {} ms",
            outcome.duration_ms
        );
        assert!(
            outcome.signal.is_some(),
            "CPU-limit kill must be by signal, got {:?}",
            outcome.exit_code
        );
    }

    #[test]
    #[cfg(unix)]
    fn sandbox_memory_limit_stops_a_hungry_skill() {
        // GIVEN a 2 GiB allocation against the 256 MiB cap:
        let exe = compile_skill("hungry", HUNGRY_SKILL);
        let mut argv = skill_argv(&exe);
        argv.push("2000000000".to_string());
        // WHEN run:
        let outcome = run_sandboxed(&argv, "", &SandboxConfig::default()).expect("run starts");
        // THEN the allocation never succeeds: no "allocated" marker, no
        // clean exit — the child dies on the failed allocation:
        assert!(
            !outcome.stdout.contains("allocated"),
            "2 GiB must not allocate under the cap"
        );
        assert_ne!(outcome.exit_code, Some(0), "hungry skill must not exit 0");
        assert!(
            outcome.duration_ms < 10_000,
            "memory kill must be fast, took {} ms",
            outcome.duration_ms
        );
    }

    #[test]
    #[cfg(unix)]
    fn sandbox_fork_limit_bounds_a_fork_bomb() {
        // RLIMIT_NPROC is not enforced for root (CAP_SYS_ADMIN), and
        // this sandbox's tests run as root — skip there with a note
        // instead of asserting a limit the kernel will not enforce.
        // The limit binds on the R630 (unprivileged cobble) and in CI.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping fork-limit test: root bypasses RLIMIT_NPROC");
            return;
        }
        // GIVEN a fork-bomb-shaped skill and a 32-process budget:
        let exe = compile_skill("fork", FORK_SKILL);
        let config = SandboxConfig {
            max_processes: 32,
            timeout: Duration::from_secs(30),
            ..SandboxConfig::default()
        };
        // WHEN run:
        let out = run_skill_json(&skill_argv(&exe), &serde_json::json!({}), &config)
            .expect("fork skill must answer JSON");
        // THEN it exits on its own (no timeout) with far fewer than the
        // 200 spawns it attempted — the NPROC limit bound it:
        let spawned = out["spawned"].as_u64().expect("spawned is a number");
        assert!(
            spawned < 200,
            "fork count must be bounded by the limit, got {spawned}"
        );
    }
}
