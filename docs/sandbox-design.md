# Sandbox design — task 368

## Decision

**Process-level sandbox now; WASM is the documented target architecture.**

Self-authored skills are Rust source. Until this task, `src/skills/sandbox.rs`
was a 5-line placeholder (`run_in_sandbox` just formatted a string) and the
loop never self-deployed by construction — every self-authored skill goes
through John's merge tap (review gate, `src/self_improve/review.rs`).

## Why not WASM now

- No WASM runtime (wasmtime/wasmer) is in the offline cargo registry cache
  (only `wasm-bindgen`); a WASM runtime cannot be verified offline here.
- Self-authored skills are Rust source. Running them under WASM needs a
  whole `wasm32` build pipeline (compile the skill to a WASM module, host
  it, adapt the skill interface) — a second workstream on top of the
  runtime.
- Process-level isolation is enforceable and testable now with `std` +
  `libc` (already a direct dependency), reusing the proven mechanics from
  the chat-command executor (`src/chat_command/executor.rs`: process
  groups, kill-tree, timeout, output caps, drain threads with grace).

## What the process sandbox enforces

(`src/skills/sandbox.rs`: `run_sandboxed` / `run_skill_json`)

- **argv-only, no shell.** The child is spawned by argv; no shell ever
  interprets the command line.
- **Fresh temp cwd.** Each run gets a new empty directory under the system
  temp dir; it is removed when the run ends. The child never starts in the
  Helix tree.
- **Scrubbed environment.** The child env is cleared and rebuilt: only
  `PATH=/usr/bin:/bin`, plus names the caller explicitly allowlists
  (`SandboxConfig.env_allow`, default empty). No Helix secrets, tokens,
  config paths, or tool/bus addresses ever reach the child. (Allowlists
  are the caller's responsibility: allowlisting a secret-bearing variable
  defeats the scrub.)
- **Resource limits (Unix).** `RLIMIT_CPU` (default 10 s), `RLIMIT_AS`
  (default 256 MiB), `RLIMIT_NPROC` (default 64), set in `pre_exec`
  before the child starts. When a limit is hit the kernel kills or
  fails the child; the run reports it, it does not hang.
- **Wall-clock timeout + process-group kill.** Default 30 s. On timeout
  the whole process group is SIGKILLed (Unix `killpg`), so backgrounded
  grandchildren die too; on Windows the child is killed directly.
  Drain threads join with a bounded grace (same shape as the executor).
- **Output caps.** 64 KiB per stream by default; excess is dropped and
  flagged `truncated`, never buffered unbounded.
- **stdin JSON in / stdout JSON out.** `run_skill_json` serializes the
  input, feeds it on stdin, and requires exit code 0 plus one JSON value
  on stdout. Anything else is an error with the stderr excerpt.
- **No Helix tool bridge inside.** The child is a plain process: no bus
  socket, no MCP client, no Helix env. `std::process::Command` closes
  non-stdio file descriptors in the child.

## What it does NOT enforce (honest limits)

- **Same-UID absolute-path reads.** A child running as the same user can
  still read files by absolute path (e.g. the repo tree, the Helix
  config). This is proven, not assumed, by the test
  `sandbox_absolute_path_reads_are_not_blocked_documented_limitation`,
  which asserts the child CAN read an outside file. Process-level
  protects against buggy / runaway skills (resource exhaustion, hangs,
  accidental writes, secret exfiltration via env), NOT a determined
  malicious local actor.
- **Outbound network.** There is no network namespace, so a child can
  still open sockets. The guarantee is only that it gets no Helix
  credentials or proxy config to abuse.
- **No seccomp filter, no UID separation.** Syscall filtering and
  UID/namespaces need privileges Helix does not have as unprivileged
  `cobble` on the R630.

True no-escape needs WASM (capability-based, no ambient authority) or
UID separation / namespaces (root-gated). That is the documented target;
this sandbox is the enforceable step that unblocks evaluation now.

## API

```rust
SandboxConfig::default() // timeout 30s, cpu 10s, mem 256 MiB, procs 64,
                         // output 64 KiB/stream, env_allow []

run_sandboxed(argv, stdin_json, &config) -> Result<SandboxOutcome, String>
run_skill_json(argv, &input_json, &config) -> Result<serde_json::Value, String>
```

`SandboxOutcome`: `stdout` / `stderr` (lossy UTF-8), `exit_code`,
`signal` (Unix), `timed_out`, `stdout_truncated` / `stderr_truncated`,
`duration_ms`.

## Eval bar (task 368.3)

All in `src/skills/sandbox.rs` tests:

- e2e: a self-authored skill (tiny Rust program, compiled with `rustc`
  in the test) runs inside the sandbox: stdin JSON in, stdout JSON out,
  correct result; cwd is the fresh temp dir (removed afterwards); child
  env is exactly `PATH` (and the allowlist case).
- Timeout kills a runaway skill (spin loop, 2 s timeout).
- CPU limit kills a busy skill (Unix, `RLIMIT_CPU`).
- Memory limit stops a hungry skill (Unix, 2 GiB alloc vs 256 MiB cap).
- Fork limit bounds a fork bomb (Unix, `RLIMIT_NPROC`; skipped when
  the tests run as root, which the kernel exempts from the limit —
  binds on the R630 as unprivileged `cobble` and in CI).
- Output cap truncates a 1 MiB stdout.
- Empty argv rejected; non-JSON stdout rejected; nonzero exit rejected.
- Documented-limitation test: absolute-path read outside the cwd
  SUCCEEDS (asserts the actual guarantee, not a false one).

## Integration point (not built here)

The evaluator compiles drafted skill source to an executable and runs it
through `run_skill_json`, checking the returned JSON. The review gate
(`src/self_improve/review.rs`, `pr.rs`) does NOT yet accept sandbox runs
as a substitute for John's merge tap: building the sandbox does not by
itself enable self-deployment. Enabling self-deployment is a separate
decision for John, after the sandbox has proven itself in evaluation.

## Wasm prototype (Wasmi, optional feature)

`src/tools/wasm_sandbox.rs` is the first step toward the WASM target
above. Build it with `cargo build --features wasm-sandbox`; the
default build links no Wasm runtime and `run_wasm_tool` refuses with
`FeatureDisabled`. It is not wired into tool dispatch, skill
evaluation, or self-deployment.

- **Runtime:** Wasmi 2 (pure-Rust interpreter, no JIT), default
  features off — no WAT text parser, no memory64, no SIMD.
- **Guest ABI:** exports `memory`, `alloc(len) -> ptr`, and
  `run(ptr, len) -> i64` packed `(out_ptr << 32) | out_len`. JSON
  bytes in, JSON bytes out; the host bounds-checks both ranges and
  parses the output as JSON.
- **No imports:** any import (WASI included) is rejected before
  instantiation (`ImportDenied`) and the linker is empty. An
  allowlist, if ever wanted, is added deliberately per import.
- **Limits:** one fuel budget covers instantiation + `alloc` + `run`
  (default 10M); a store limiter caps linear memory (default
  16 MiB, initial and `memory.grow`), instances, memories, and
  tables; module/input/output byte caps are checked host-side;
  `start` sections are rejected; fresh store per call.
- **Tests** (`cargo test --features wasm-sandbox wasm_sandbox`, WAT
  fixtures compiled by the dev-only `wat` crate): computation
  JSON-in/JSON-out, import denial, fuel exhaustion trapping instead
  of hanging, `memory.grow` past the cap denied (and succeeding
  under a roomy cap), oversized initial memory failing
  instantiation, invalid module / missing exports, size caps.

Honest limits: fuel bounds instructions, not wall-clock (module
validation time is bounded only by the module size cap); it runs
in-process, so the process sandbox stays the outer layer for
anything needing OS access; guests are precompiled `.wasm`, and
compiling skill source to `wasm32` remains the separate pipeline.
