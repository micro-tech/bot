# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

---
### Fixed (task 520)
- Home Assistant staged-approval ids collided: stage() built the id from unix millis alone, so two changes staged in the same millisecond (parallel HA tests marching in lockstep, or real back-to-back temperature plus vacuum staging) silently overwrote each other in the pending store — John could approve a different change than the id he was shown, and Ubuntu CI reds on the flaky discover_status_stage_approve_flow test. Ids now carry a process-wide atomic sequence suffix (ha-{millis}-{seq}, still one token to copy). Regression test stages 1000 rapid changes and asserts every id unique. Test token temp dirs are unique per call so parallel tests cannot truncate a shared token file under a concurrent read. No assertion weakened, no test serialized or gated.

### Added (task 507)
- ACE playbook phase C2: deterministic Curator delta merge plus held-out gate. `helix eval playbook propose --run DIR` runs the Reflector (or `--reuse-reflections` for the draft John already read), merges bullets as a delta only — add with never-reused pb IDs (id_high_water header survives pruning the highest bullet), dedupe at normalized token similarity 0.60 into the existing bullet with source merge and counter increment, outcome counters from the source run train split only (coarse whole-playbook attribution, held-out never tunes counters), prune proposals for harmful x>=3 and x>h, section cap 20, and total 60-bullet/6000-char caps weakest-first, every removal/rejection listed with its reason in playbook-delta.md, existing wording never rewritten. Held-out gate runs candidate vs current on the same profile/backend at repeats >=3 per arm (full manifest by default so train rates feed the gaming flag; --held-out-only cheaper with gaming stated unassessed): held-out pass-rate drop or all-infra inconclusive marks the proposal REJECTED and the CLI exits nonzero, train-up plus held-out-down flags metric gaming suspected, weak-gate warning while held-out is 3 tasks, --no-gate writes an UNGATED not-mergeable draft, counter-only identical-injection deltas skip the gate as noise with the reason stated. Proposal and delta land in the run dir only; the tool never writes eval/playbook.md and landing stays a PR John merges. Eval reports now carry playbook_version for gate-arm evidence. Runbook and flow diagram in eval/README.md.

### Added (task 511)
- Crew reporting chain as code: Sergeant Rosey (check-register balance/security), Sentinel (security watch), and Sergeant Trace (Gmail spam, report-only) file evidence reports to Corporal Radar, who collects and synthesizes for John. Deterministic chain definitions carry topics plus local-only/report-only flags; dispatch injects chain orders into source/Radar prompts and the commander prompt orchestrates source-first then Radar (depth 1 means Radar cannot spawn Rosey himself), shipped persona seeds carry the section, and live chain personas upgrade-append it with backups rotating and pending drafts still blocking. New report_file/report_collect tools ride crew allowlists and core toolsets. Append-only ledger at reports/report_ledger.jsonl (0600) folds filed/collected/delivered across restarts; filing requires evidence numbers or checked/found lines, bare done and promises reject, missing sources are named never invented. Whole chain pins local-only by role at dispatch, so finance/mail/security never ride Gemini/cloud; Trace stays report-only. Mess-hall REPORT closure now requires evidence and assignment open/close events persist to the ledger. Radar alias resolves to corporal-radar.

### Fixed (task 506.5)
- Reflector live drill dropped 7 of 7 draft bullets with JSON parse trailing characters: the local model emits valid JSON followed by prose or a code fence, and the strict parser rejected the whole reply. parse_reflections now extracts the first complete JSON value via a stream deserializer (balanced, string-aware), trying each candidate start so leading prose works too, and ignores the rest. Concrete/secret-ish validation and bullet caps unchanged; malformed JSON still drops with a reason. Tests cover trailing prose, code fence, leading prose, nested braces in strings, malformed, and validation-after-extraction.

### Fixed (task 519)
- Code-fix autonomy could never land a fix: verification ran `cargo test --lib` through run_shell with no timeout, inheriting the 60s `[shell]` default, so the process group was killed and the fix reverted every time (Dec 30, Jan 1) regardless of quality. Verification and model-chosen run_shell calls in the fix loop now carry an explicit 900s budget (model-set timeouts respected, 3600s ceiling unchanged, revert-on-red preserved — a timeout still reads red, it just has to be a real hang). Transient tick failures no longer arm the fixer: a network-capture-log tick whose MCP wire call hiccuped (Jan 1 02:16, recovered by the 5 AM report) is classified transient, stays in the nightly review, and is logged only; mixed nights attempt actionable errors only, and a transient-only night reports propose-only. Classification is narrow — non-MCP capture failures and other MCP errors stay actionable.

### Added (task 506)
- ACE playbook phase C1: eval trajectories now record real per-round steps (tool calls with bounded arguments, paired observations with result bytes, llm_call_count 1 per round, playbook version in extra) via an opt-in round recorder in chat_with_tools, replacing the synthetic two-step trajectory. eval/playbook.md format parser/validator (stable pb IDs, helpful/harmful counters, 60-bullet/6000-char caps), profile playbook field with desktop-noplaybook A/B control, system-message injection. helix eval reflect drafts candidate bullets from train-split trajectories only (held-out never read, enforced and tested) on the pinned local backend, at most 2 per failed task with evidence quotes, concrete/secret-ish validation dropping malformed bullets, abort-no-write on unreachable backend, no silent fallback. Draft only: Curator and held-out gate are phase C2, landing is a PR John merges.

### Fixed (task 505.7)
- Orphan tool-call HTTP 400 at the round cap: the grace round in both tool loops (commander call_ollama_tools and sub-agent chat_with_tools) pushed a user stop message directly after unexecuted assistant tool_calls, so strict OpenAI-compat backends rejected the next request (eval fix-failing-logic, round 26). Grace rounds now answer unexecuted calls with synthetic not-executed tool results first, and every request body passes through repair_tool_call_history, which inserts synthetic results for calls missing one (round cap, compressor or history-cap pair splits, partial multi-call) and drops stray tool results whose call was summarized away. Well-formed histories pass through unchanged. Eval profile max_tokens tightened 4096 to 1024 (desktop, server, and the code default) after final-answer rounds ran 137-144s; reasoning_effort stays none. Regression tests cover round-cap, partial multi-call, and compressor-drop orphan shapes.

### Fixed (task 505.6)
- Eval drill rerun still timed out every task at 600s: chat_with_tools sent no max_tokens or reasoning_effort, so Magnitude defaulted to high reasoning with a 32768-token cap and each round could run minutes at ~34 tok/s; retry-on-timeout then re-billed the same generation. Profiles now carry max_tokens (default 4096) and reasoning_effort (default none), threaded into every request body (OpenAI kind max_tokens plus reasoning_effort, Ollama kind options.num_predict), eval uses a single-attempt no-retry policy, each model round prints wall time and tool names, and eval never spawns MCP servers (process-wide MCP kill switch plus static-only tool definitions). Bounds are recorded in the ATIF harness block. Tests cover profile defaults and validation, per-kind request-body shape, single-attempt failure, round-progress reporting, and the MCP process disable.

### Fixed (task 505)
- Eval lab drill 505.4 first run scored 0 of 30: the runner chdirs into each task copy and never restored between runs, so relative eval/out paths re-pointed at the task copy and 29 fixture copies failed; the relative shell-confinement base also made run_shell unusable on run 1, so the model looped to the 600s timeout with no working edit/test path. Eval dir, out dir, and config path are now absolutized at startup (config path handed to the MCP client, killing the config.toml warning), all fixtures and hidden tests are preflight-checked before any backend call, cwd is restored between runs, and each run prints a flushed progress line with verdict and wall time. Regression tests cover fixture copy after chdir and missing-fixture preflight aborting before an unreachable backend is probed.

### Added (task 505)
- Harness eval lab core, phase B1 of the spec John approved Dec 30: `helix eval --profile NAME` runs a fixed Rust task set (`eval/tasks.toml`, fixtures in `eval/tasks/`, hidden tests in `eval/hidden/`) through the real worker loop with an eval-only tool allowlist (repo read/grep/glob, scan, shell confined to the run root, fetch_ref, skill_lookup — no mail, mess hall, Home Assistant, server updates, spawn, browser, or MCP/OKF tools), scores deterministically (cargo test, hidden tests, answer contains), and writes report.md plus report.json with one ATIF trajectory per run carrying eval task/profile/split/repeat/scorer/wall fields and a harness block in extra. B1 ships 10 draft tasks for John veto (7 train, 3 held-out; B2 grows to 20 at 14/6) and local-only desktop/server profiles pinning [[backends]] entries by name. No silent fallback: unreachable or non-LAN pinned backend aborts before any task; infra verdicts (backend down, timeout, scorer cannot run) are split from task failures and excluded from pass rates; flaky tasks across repeats are named. Manual CLI only, no nightly routine, no cloud profiles (budget gate tested ahead of B2), no skill optimization loop, never live self-edit. Authoring guide in eval/README.md.

### Added (task 503)
- Reference-based tool results, phase A1 of the harness-lab spec John approved Dec 30: on model loops, oversized results from read_log, repo_read, repo_grep, display_file, run_shell, and mess_hall_read (over the [tool_refs] inline_chars threshold, default 4000) are stored once in a handle table and the model receives a tool-ref envelope with byte and line counts plus a bounded head and tail preview instead of the whole payload. New fetch_ref tool returns capped head, tail, lines, grep, and bytes slices with position metadata, and joins the commander and worker core tool sets so refs are never trimmed unreadable. Refs are ephemeral and scoped to session plus agent (commander stable across turns, fresh per sub-agent run), deduped by content hash, capped per session with LRU eviction, spilled over 1MiB to the runtime tool-refs dir at 0600 and swept at startup. display_file payloads are local-only: no preview or fetch on a cloud backend, and previews left in history are redacted before a Gemini turn. Slash commands and other non-model callers still get raw results; small results and errors pass through unchanged. Code-as-action stays out.

### Fixed (task 502)
- Desktop routing visibility: the health-ladder fallback note (LocalOllama unreachable, fell back to LanOllama) now rides failure and timeout sub-agent reports too, not just success — a desktop-down 5 AM run no longer reads as a routing mystery. Endpoint assignment extracted from main.rs into assign_ollama_endpoints; positional fill now skips entries already assigned by name, so with only one name match the other slot gets the leftover entry (or stays on env fallback) instead of silently duplicating the matched entry. Tests cover name match in both config orders and one-name-match cases.

### Changed (task 498)
- Speed batch 2 from the Dec 28 performance audit. Bench harness first: benches/speed.rs, hand-rolled with harness false and no criterion dependency, covering compressor estimate/compress, exec and tool log appends, bus publish, and tool-definition serialization; run cargo bench --bench speed with an optional substring filter. Sub-agent chat_with_tools now mirrors the commander bounds it was missing: context compressor per round, history cap 121, tool results truncated to the same 8k head, and tools execute via block_in_place on the multi-thread runtime instead of pinning a Tokio worker (direct call fallback on current-thread test runtimes). Exec log and tool log cache the open handle plus byte count, so an append is write plus sync_data only; same records, durability, and rotation, with reopen after rotation or write error. Gemini uses one shared client, Home Assistant blocking clients are cached per timeout, and the embedding client is shared, so connections are reused instead of rebuilt per call. Bus log appends no longer stat the file per streamed token; existence is rechecked every 1024 writes, bounding external-delete staleness.

### Fixed (task 497)
- Red CI on PreRelese tip 57ee49c (both OS): fmt and clippy clean, one lib test failed. compose_missing_file_appends_injection_reminder still asserted commander text starts with the job prompt, but task 491 intentionally puts the seeded AGENTS.md index first and task 496 verified with check only, not tests. Test now asserts index first, job block intact, injection reminder after the job.

### Fixed (task 496)
- Persona merge break: PR 195 AGENTS.md index and PR 197 SKILL.md index collided in composed_commander_text_in (parts not in scope, Option returned from String fn) and broke the R630 build; sub-agent composition had also lost the AGENTS index. Both compositions now combine AGENTS index, persona body, job plus skills index, and reminder.

### Fixed (task 493)
- Unclosed delimiter in handle_slash_command broke the R630 build after PR 187 merged: the updates arm was missing its closing braces before the nest/ha arm (braces restored in PR 192). Follow-up: updates added to the slash-command normalizer so /updates typed in chat reaches the deterministic handler instead of the model.

### Added (task 495)
- SKILL.md index-card loader: on-disk skills in the runtime skills dir (HELIX_SKILLS_DIR override), one folder per skill with SKILL.md or flat .md files, frontmatter name/description/enabled. Indexing reads only the 4KB frontmatter head; a master index of name, description, and path only is injected into commander and sub-agent system text, and the new skill_lookup tool loads exactly one skill body on demand — bodies never all enter context. Strict name charset, canonical path must stay inside the skills dir (symlink escapes refused), 64KB body cap, optional HELIX_SKILLS_ALLOW allowlist, disabled example template in assets/skills.

### Fixed (task 489)
- Wire MCP timeouts/health: per-server exponential backoff (15s doubling to 300s) so a sick wire server fails fast instead of a 30s handshake on every call; a timed-out tools/call or tools/list now evicts the hung connection instead of poisoning every later call; per-call timeout plumbing lets network capture budgets (interfaces probe now 15s, capture 60s) cancel the MCP call itself instead of abandoning a blocking thread. The one transport reconnect retry bypasses backoff; success clears health.
- OKF 404 poller: configured server_url is normalized (pasted /okf or /okf/manifest.json suffix stripped, no more /okf/okf/manifest.json), poller backs off exponentially to a 1h cap on consecutive failures, logs first failure then every 10th plus recovery, and the duplicate hot-reload error log is removed — a wrong target no longer spams the journal twice a minute.
- Durable tool-call log: logs/tool_calls.jsonl records dispatch and direct MCP calls (network capture/map/chat handlers bypass tools::execute) with timestamp, source, tool, arg keys, outcome class (ok/error/timeout/blocked/unknown), duration, and result bytes only — never arg values or result bodies. 0600, rotation at 16MB. Exec-log outcome now uses the same classifier instead of calling MCP errors ok.

### Added (task 488)
- Sergeant Quarters, Home Assistant controller: shipped persona seeded to agents/home-control.md, crew-registry aliases (quarters, home-assistant, nest, roomba, vacuum, thermostat), @Quarters input seed, commander routing. Dispatch pins the role local-only by role; persona backend local_ollama. home_assistant tool extended past Nest climate: discover lists climate and vacuum entities, vacuum_status reads Roomba state/battery free, vacuum_start/vacuum_stop/vacuum_dock stage pending changes exactly like set temperature/mode — John applies with /ha approve <id> (/nest kept as alias, both now recognized typed in chat), model cannot approve its own house action.

### Added (task 487)
- Home Assistant Nest control: `[home_assistant]` config (disabled by default, local-only URL gate — private IP, localhost, or .local; default HA http://192.168.1.154:8123, Nest device .244 noted), long-lived token from R630 env `HOME_ASSISTANT_TOKEN` or a 0600 token file, never config or chat. `home_assistant` tool discovers climate entities and reads mode/current/target directly; set temperature/mode validates against the entity range and supported modes, then stages a pending change (10-minute expiry) that only John applies with `/nest approve <id>` — the model cannot approve its own change. `/nest status|discover|pending|discard` slash commands added.

### Fixed (task 486)
- Install config zeroing for good: deploy install.sh now versioned in repo, refuses when no nonempty config survivor exists in primary, /etc, or newest backup, backs survivor up outside both locations, restores after pull, post-verifies both copies nonempty identical runtime-user owned 0600. Installer restores newest nonempty .bak when both live copies empty instead of embedded default, syncs primary to /etc after chat-mcp/browser hooks edited primary only, fixes config ownership to runtime user 0600, divergence now fails verification.

### Added (task 485)
- Filing Cabinet web storage: + button in the chat input uploads into the Filing Cabinet (manifest + sha256, 0600), money documents (csv/xlsx/pdf/ofx/qfx) default to Sergeant Rosey finance-2027 drawer for next year money handling, other files to uploads; drawer allowlist uploads/finance-2027/documents/township. Token-gated cabinet list panel with per-file Download buttons; download verifies cabinet hash and serves attachment. Rosey persona orders: finance-2027 is her local-only intake, inventory and dry-run before register work, hash mismatch stops work.

### Added (task 482)
- ATIF trajectory export: `helix export-trajectory [path]` writes an ATIF-v1.8 `trajectory.json` (agent name/version/model/tool definitions, sequential system/user/agent steps, tool calls paired with observations, session/trajectory ids, final_metrics token/cost/step totals with llm_call_count in extra, embedded subagent_trajectories, extra metadata). Built from chat history, exec log (metadata only — arg keys and outcome summaries, never values or result bodies), and the sub-agent registry; runtime-trace builder carries the rich in-memory form. Export is explicit-only and runs in spawn_blocking with an atomic write — nothing hooks the chat/tool hot paths. Deterministic canonical serializer plus structural validator; docs in docs/trajectory-export.md.

### Added (task 481)
- Major Cobble jr, Army Corps of Engineers: shipped persona, crew registry, @Major input seed. Per-agent backend assignment via persona `backend:` pin; Major and buildout orders dispatch over the hub to Cobble jr ONLY (overrides any requested backend, never the health ladder, no silent fallback, hub failure loud with task id). Reply watchdog: no reply by the 30-minute ack deadline (HELIX_COBBLEJR_ACK_SECS) resends once with the same task id, then troubleshoots (hub health, watcher, task age) and reports; task stays outstanding, never auto-failed or rerouted.

### Changed (task 480)
- Mess hall is now a roomy pop-up window (1100px/88vh) instead of the cramped sidebar panel: 18px default type, A−/A+ controls (14–28px, saved), speak-aloud toggle preserved in sidebar and pop-up (synced), Esc/backdrop/close, scroll position kept while reading up.

### Added (task 479)
- Sergeant Rosey (formerly Ledger), base accounting agent: shipped persona seeded to agents/base-accounting.md, crew-registry specialty/aliases (accounting, bookkeeper, ledger, bank/checking register), input-history seed @Rosey. Dispatch pins the role local-only by role, not just finance keywords — register work never reaches Gemini/cloud. Roster audit: Rook command/audit, Radar signals/dispatch, Vera chat-task accuracy, Sentinel security/financial recon, Lance code drafting, Trace Gmail spam monitor (report-only, no removal/archive/delete; self-improve is Lance alone, loop-worker is internal mechanism), Rosey accounting plus one-time .csv move to Filing Cabinet (dry-run manifest, sha256 dedupe, name-conflict flags via plan_csv_migration).

### Added (task 477)
- Mess-hall speak-aloud: 🔊/🔇 button by Mess hall, saved in localStorage, polls even with panel closed when on, new posts only (no history replay) read in each agent voice via serial speech queue.

### Fixed (tasks 457/475)
- Commander prompt trimmed to 1159 bytes, keeping Sentinel-by-name and crew coordination; CI tightness assert green.
- Removed unused sqlx dependency left by hy_evo retirement; warning-free bar restored.

### Changed (learning A+B, tasks 460-463)
- Retired dead hy_evo; NodeResult moved to src/node_result.rs.
- Self-improve config honesty: dead keys removed, phase arms enforced, draft local-pinned.
- Learning intake: trajectory tips/rubrics, MemDirector lessons, Anchor gate, GUARD split, Rook promotion post. Routine stays disabled.

### Added (problem DAG + reliability compare, tasks 465/466)

- **Problem DAG** (`src/problem_dag.rs`): checker-gated decomposition — subgoal nodes with dependencies, parent closes only when dependencies are done with evidence, parallel-ready nodes assigned via Rook mess-hall ASSIGN/REPORT, blind review by a non-owner, replan on failure under attempt cap, atomic JSON checkpoint surviving restart, node cap, per-node prediction field. Fault-isolation path mode (John method): ordered chain, known-good elimination, test point per link, first failing link is the fault, downstream waits for upstream, binary-search option on long chains. Technique router: local LLM picks solving technique (follow-path, half-split, known-good swap, divide-conquer, differential, five-whys, reproduce-first, one-variable, working-backwards, simplest-first) with rationale/confidence, deterministic fallback, DAG per technique, switch on stall with reason recorded, outcomes feed reliability compare. Self-repair escalation ladder: error-log/restart/Sentinel detection, diagnose via technique router, fix in scope by assignment, code changes to proposal/PR queue only (never merge/restart live), uncertain or risky escalates Rook then John with evidence and options, signature dedupe, cooldown, daily cap.
- **Reliability compare** (`src/reliability.rs`): same-task success vs failure trajectory diff, capable-vs-reliable flag, suspect-context audit note for MemDirector retrieval, predict-then-test prediction check, trajectories built from exec-log records.

### Changed (reasoning engine updated, task 458)

- **Kept and wired**: src/reasoning, [reasoning] config, and Bayesian belief state stay; the dead cycle is replaced. A seeded reasoning-cycle routine (every 20m, local-only) gates on enabled/default_goal/backend and tick intervals (minutes) for cycle/metrics/health.
- **Real signals, real assignments**: escalated mess-hall assignments, error-log tail, Sentinel scan hits, and MemDirector invalidations feed a local backend for strict-JSON hypotheses (deterministic fallback when the model is down or unparseable; quiet when no signals). Each hypothesis becomes a Rook ASSIGN @Owner tracked by the mess hall; REPORT evidence updates belief (evidence text kept), confirmed posts an action note, refuted closes, uncertain gets a follow-up assignment.
- **Adaptive effort + verifier + long horizon**: difficulty routes simple cycles cheap/short and hard cycles to hard_backend with more rounds (local-first always); an independent verifier blocks evidence-free closes; goal progress tracks done/unfinished, strategy-failing, mission-finished; context cap, retry bound, and memory hygiene guard the cycle. Reason-Plan-ReAct: reasoner proposes, Rook assigns, crew executes, REPORT feedback returns.
- **Harness layer**: guarded decision reuse keyed by signal signature (invalidate on uncertain/new evidence), hard per-day iteration/token caps plus lifetime cycle cap, progressive disclosure (simple prompt short, hard discloses detail), versioned cycle metrics (cycles/confirmed/refuted/reuse hits/tokens). No self-editing harness; self-improve stays gated separate.
- **Reflexion**: outcomes write to curated memory under MemDirector policy; confirmed lessons promote to slow memory.

### Added (agent pillars phase 2, tasks 470-474)

- **Curiosity budget, time/staleness, structured crew protocol, rollback checkpoints, machine-checked constitution** in `src/pillars/`: exploration capped daily, freshness half-life decay, evidence-required crew messages, capped checkpoints, house rules enforced in code (merge/master/restart/email/spend/delete need Johns approval).

### Added (agent pillars phase 1, tasks 467-469)

- **Goals hierarchy** (`src/pillars/`): mission/child goals, effective priority with parent floor, idle drive for Rook.
- **Self-model introspection**: capability/config summary with secret-shaped values redacted by construction.
- **Trust/reputation**: Beta-smoothed per agent/backend scores from assignment outcomes; routing hint, never a hard gate.

### Changed (Rust toolchain 1.100.1)

- **Rust pin**: rust-toolchain.toml channel 1.100 to 1.100.1 (released 2026-11-27) and CI toolchain 1.100.0 to 1.100.1, so local, R630, and CI builds all use the same patch release. Cargo rust-version (MSRV) stays 1.99.0.

### Changed (version bump)

- **Version bump**: Cargo.toml 1.0.2-pre to 1.0.4-pre (Cargo.lock updated); UI bundle version 2026-11-18-v2.3.1 to 2026-12-21-v2.3.3 in the two hardcoded spots (HTML comment + brand span). Cargo version flows to a2a_handler.rs / unix_socket.rs via CARGO_PKG_VERSION automatically.

### Changed (web UI Update button runs install.sh with sudo password; Restart merged away)

- **One button**: Update and Restart are merged into **Update / Restart**. It runs John's own `./install.sh` (found at the checkout's `install.sh`, else `~/install.sh` where it lives on the R630) — pull, config-safe build, installer, and the final `systemctl restart helix` are all install.sh's job, so the separate Restart button and the `/ops/restart` endpoint are removed. No more reimplemented pull/build/installer sequence in the web server, and no more buttons that die at a headless sudo/polkit prompt.
- **Password prompt**: clicking the button opens a real password field (not `prompt()`). The sudo password is sent in the POST body over HTTPS only — the UI will not ask on a plain-HTTP page and the backend refuses the password on a plain-HTTP listener — behind the existing web-token gate. It is validated up front (`sudo -S -v`, fed on stdin) so a wrong password fails in the UI instead of mid-build, then piped on stdin to the detached job; the job's wrapper feeds it via `sudo -S` to every sudo call install.sh makes (the `sudo -n` keep-alive tick passes through untouched), so the run never depends on the sudo timestamp surviving the build. The password is never logged, never written to disk, and never in argv; while the job runs it lives in the job shell's environment (readable via `/proc` by the same user — the stated tradeoff of feeding sudo inside install.sh) and is unset when the job ends. Without `systemd-run` cgroup escape the endpoint refuses rather than letting install.sh's restart kill the updater mid-install.

### Changed (cleanup: archive old reviews, drop tracked backups)

- Moved the four root code/harness review files to docs/archive/reviews/ (content unchanged) and removed three tracked .zed task-list .bak files; .gitignore now covers *.bak and *.bak-* so backups stay out of the tree. Prep for eventual PreRelese to master release; hartbeat.md and push.sh stay (both referenced/live). Also removed the stale .doc/markmap tree (28 files, untouched since Oct, no code/CI/build references and no generator) with its two duplicate build-markmaps scripts and the markmap rule file; the live nightly diagrams in docs/diagrams stay.

### Fixed (agent roster alias duplicates; Intelligence Specialist is Sentinel)

- **Root cause**: the web UI re-unioned the already-merged server roster with raw registry records keyed by display name, recreating duplicates (Corporal Vera twice, Private Lance beside Loop Drafter, Sergeant Trace beside Loop Worker) and double-counting runs. The UI now renders the server roster as-is; records only flip working status/last task live, keyed by canonical role.
- **Canonical registry identity**: spawn records named by display name or job title land on the canonical role (Corporal Vera → chat-task-read, Private Lance → loop-drafter, Sergeant Trace → loop-worker, Intelligence Specialist → sentinel), including persisted records folded on load. Spawn hints stay display names so mess-hall drop-by keeps its tools (canonical chat-task/loop hints trip toolsets that omit mess_hall_post).
- **Intelligence Specialist = Sentinel**: title aliases (Intelligence Specialist, Scout & Financial Recon) resolve to sentinel everywhere — auto-build never creates intelligence-specialist.md (shipped sentinel seeds instead), a stray alias persona file is hidden/merged into the Sentinel row, detail/history merge, and the commander prompt names the crew identity. Stray alias files are never deleted by code; renaming them to .bak-dupe by hand is optional cleanup.
- **Crew specialties + routing**: each crew member carries a specialty and title aliases in persona frontmatter (seeds, auto-build, and Upgrade persona all write them; one central registry in persona.rs, seeds checked against it). Colonel Rook: command/readiness/crew coordination. Corporal Radar: signals/scuttlebutt/report synthesis. Corporal Vera: chat task reading/accuracy. Sentinel: security watch/intelligence/network/canary/financial recon. Private Lance: code drafting. Sergeant Trace: loop work/execution tracing. Spawning by specialty or title (intelligence, security watch, scuttlebutt, code drafting, …) routes to the owning crew member and never auto-builds a duplicate; roster rows and agent detail carry the specialty, and the commander prompt routes by specialty instead of inventing specialists.

### Added (MemDirector policy over slow/fast memory; mess hall topics/drive)

- **Six-tuple memory policy**: writing/conflict/topic/retrieval/fusion/answering as explicit config (`src/memory/policy.rs`), heuristic-routed per write/read (temporal -> prefer-latest, exact -> exact-label lexical, list -> keep-both, long -> summary-only), overridable via a `policy` tool arg, echoed in every memory tool result. No trained router, no new LLM.
- **Conflict validity**: entries carry scope, topic, and a valid flag; a newer fact invalidates an older same-cue entry only inside the same scope, invalidated entries stay as marked history. keep_both for one-to-many facts, replace_many, summary_only/no_write writing modes. Old curated_memory.json loads unchanged.
- **Hybrid retrieval**: BM25 lexical evidence fused with structured cue/topic/scope/slow-layer evidence under policy fusion weights; only valid unexpired entries surface; exact-label answering needs an exact cue.
- **Mess hall drive**: twelve rotating seed topics per drop-by slot plus a standing drive per crew member (Rook readiness, Vera accuracy, Radar signals, Sentinel watchfulness, Lance learning, Trace craft); quiet room opens with the topic and a question, live conversation wins. Persona seeds/template/upgrade carry the drive line.

### Fixed (mess hall empty all day)

- **Drop-by routine could never post**: it fired as one unnamed sub-agent told to spawn two crew (sub-agents cannot spawn, depth guard), and persona tool allowlists omitted mess_hall_read/post anyway. Helix now handles the routine in-process, spawning two named crew in rotation directly; each reads the room first, then posts one short line. Mess hall tools ride along in every sub-agent toolset. If neither posts, an honest Helix line records the drop-by. Grounding rule added to commander prompt, persona template/seeds, and upgrade path: read the room before reporting on it, never invent crew chat, never roleplay a named agent.

### Fixed (task 446 - /emotion unavailable with server running)

- **Doubled MCP reply broke state parsing**: emotion-bubble-mcp returns its report as both structuredContent and a JSON text block; the MCP client joined both, so the reply was two JSON documents and strict parsing failed, making /emotion report unavailable (and observe inject nothing) while the server ran fine. The client now drops a text block identical to the structured payload, and the emotion parser reads the first JSON value and ignores any trailing duplicate. Error text still never counts as state.

### Added (slow/fast curated memory)

- **Cue -> implication memory, hard-coded**: `memory_write` stores episodic entries in the fast layer (30-day TTL default), `memory_read` recalls by cue with slow standing knowledge first, `memory_promote` moves a durable entry into the slow layer (no expiry, promotion-only). The curator writer is state-aware: exact duplicates refused, same cue supersedes with history kept, similar entries reported back. Inspectable JSON store (`curated_memory.json`, gitignored); docs in `docs/memory-slow-fast.md`. Also declares the missing `mess_hall` module in lib/main so PreRelese compiles again.

### Changed (Sentinel watches the network)

- **One combined hourly routine**: the separate `network-capture-log` routine is folded into `sentinel-watch`. Each watch appends the hourly network-capture line in-process (fail-soft) before dispatching Sentinel, whose task now includes reading `logs/network_capture.log` and reporting anomalies/missing/stale. Existing `routines.json` migrates on load: legacy network entry removed and Sentinel task updated, preserving enable choices and edited task text; if Sentinel is disabled but capture was on, the legacy entry is kept so the log does not silently stop.

### Fixed (task 446 - /emotion never invents a mood)

- **Slash commands typed in web chat are system commands**: UI sends slash text as slash_cmd and the server intercepts known slash verbs in the chat arm (same auth gate), so /emotion can no longer reach the model and come back as an invented mood report. /emotion validates sector/valence/arousal JSON and otherwise reports unavailable with the config hint (placeholder /path/to/emotion-bubble-mcp command will not spawn). Example config gains the commented emotion blocks; docs/emotion-bubble.md gains install copy step and troubleshooting. R630 live drill 446.4 still pending.

### Added (task 430 - per-agent TTS voice)

- **Each agent speaks in its own voice**: browser sends the reply sender, Helix resolves explicit voice > persona-file frontmatter voice (tts_voice/rate/pitch_semitones/style) > [voice.agents] config map > default_voice, forwards preset/speed/pitch/style to the voice box, returns x-helix-voice header. Unknown agent falls back, never errors.
### Added (Wasm tool sandbox prototype — Wasmi, optional feature)

- **`src/tools/wasm_sandbox.rs`**: first step toward the WASM target in `docs/sandbox-design.md`. Optional Wasmi 2 host behind `--features wasm-sandbox` (default build links no Wasm runtime; `run_wasm_tool` refuses with `FeatureDisabled`). Guest ABI: exports `memory`, `alloc(len) -> ptr`, `run(ptr, len) -> i64` packed output pointer/length; JSON in, JSON out, host bounds-checks both ranges.
- **Deny-by-default**: any import (WASI included) is rejected before instantiation and the linker is empty; one fuel budget covers instantiation + `alloc` + `run` (default 10M, exhaustion traps as `OutOfFuel`); store limiter caps linear memory (default 16 MiB, initial and `memory.grow`), instances/memories/tables; module/input/output size caps; `start` sections rejected; fresh store per call.
- **Not wired in**: no tool-dispatch, skill-eval, or self-deployment path uses it yet; guests are precompiled `.wasm` (skill-source-to-wasm32 pipeline remains separate).
- **Tests**: WAT fixtures (dev-only `wat` crate) cover computation JSON-in/JSON-out, import denial, fuel exhaustion, memory-grow denial under a one-page cap (and success under a roomy cap), oversized initial memory, invalid module/missing exports, and size caps.

### Fixed (task 448 - TTS long text chunking)

- **Speak no longer fails over 2000 chars**: voice client chunks at sentence boundaries (max 2000 per request), synthesizes sequentially, merges WAV data payloads, no truncation. Endpoint total cap 20000 chars.

### Fixed (tasks 441/447 - backend label follows actual source)

- **Canonical `[[backends]]` config section**: `[[ollama]]` is now a deprecated alias (both merge, canonical first, duplicate names keep first with a warning, rename warning at startup), so a llama.cpp desktop entry no longer lives under an Ollama heading. Existing configs keep working unchanged.
- **Errors and web picker no longer call llama.cpp Ollama**: optional label field on each [[backends]] entry wins; otherwise kind-derived (Ollama server / llama.cpp desktop). Turn failure, unreachable, model-missing, empty-content and tool-loop errors carry the display label; backends_json emits real kind. Routing ids unchanged, no url/api_key sent to browser.

### Added (task 446 - emotion-bubble pre-process hook)

- **Helix calls emotion_observe before the LLM runs** (web chat + user_input) on the emotion-bubble-mcp server named in [emotion], prepends the tone hint per guardrail off/middle/on, timeout/failure proceeds without mood. /emotion shows debug state. Analyzer stays in emotion-bubble-mcp pointing at Ollama on .149. Install/config in docs/emotion-bubble.md. R630 live drill 446.4 pending.

### Added (task 444 — You.com free web search via remote MCP)

- **MCP client gains streamable-HTTP transport**: `[[mcp.servers]]` entries take exactly one of `command` (stdio subprocess, existing) or `url` (remote HTTP, new), plus optional `[mcp.servers.headers]` whose values are never logged. Both/neither entries are dropped with a startup warning. Same lazy connect, 30 s handshake, 120 s call timeout, reconnect-once, and `mcp__<name>__<tool>` namespace as stdio.
- **You.com free search**: `name = "you"`, `url = "https://api.you.com/mcp/free"` — 100 queries/day, no key, tools `you-search`/`you-extract`/`you-discover` as `mcp__you__*`. Privacy: queries leave the machine; never finance or private data. Docs in `docs/mcp.md` + `docs/configuration.md`.
- **Tests**: config parse, command-xor-url validation, transport selection, header build (values never echoed); ignored live tools/list test against api.you.com (sandbox egress to api.you.com timed out, so live proof is the R630 drill, 444.4).

### Added (task 437 — OpenAI-compat backend protocol for llama-server)

- **`[[ollama]]` entries gain `kind = "ollama"|"openai"` + optional `api_key`** (default `ollama`, back-compat; invalid kind drops the entry with a startup warning). Entry names (`server`/`desktop`) are unchanged, so the backend ladder, web picker, routines and chat-command envelope are untouched. `kind = "openai"` speaks `/v1/chat/completions` + `/v1/models` (llama.cpp `llama-server`, or Ollama's own `/v1`), sends `Authorization: Bearer <api_key>` when configured (never logged), skips the keepalive/preload heartbeat (llama-server holds its model resident), and drops the Ollama-only `keep_alive` field.
- **Wire translation**: non-stream `choices[0].message`, SSE streaming (`data:` lines, `[DONE]`, tool-call deltas reassembled by index), tool-call `function.arguments` as a JSON string (parsed on receipt, re-serialised verbatim when echoing history), `usage.prompt_tokens`/`completion_tokens` metering (`stream_options.include_usage` on streaming turns), `generate()` mapped to a single-user-message chat completion. Threaded through the bus handler/tool loop, `OllamaLlmImpl` (sub-agents, persona drafting), the router generate path, ladder health probe, and main.rs listeners.
- **Tests**: 11 new mock/contract tests (kind defaulting + typo rejection, SSE parse, null-content/string-arguments normalisation + round-trip, `/v1/models` probe with bearer auth, streaming tool-delta reassembly, mock `/v1/chat/completions` chat/generate/tool round-trip, OpenAI usage parse, no-`keep_alive` request shape). Live ASUS install + drill remain John's steps (437.4/437.5); rollback is flipping the entry back to Ollama.


### Fixed (task 440 — SECURITY: config secrets reached the browser; redactor missed MAIL_PASS-style keys)

- **No config push is unredacted anymore**: after web-token auth the server pushed the FULL raw `config.toml` to the browser for the editor — that path is gone. Connect, post-auth re-push, and save echo all carry `redacted_config_str` output; auth gates writes, it never unredacts. (Dec 6 exposure: a live mail password transited the browser in a console paste; value burned, John rotating — never recorded.)
- **Redactor hardened** (`src/io/web_server/auth.rs`): broad key-pattern approach kept (fits the line-based editor; allowlist would break editor round-trip), fragments now include `pass`/`pwd`/`session`/`cookie`/`bearer`/`private` — `MAIL_PASS` and `BW_SESSION` shapes covered. The scanner masks secret assignments at top level, nested in inline tables (`env = { BW_SESSION = ... }`), in comments, and across multi-line string/array values (continuation lines blanked).
- **Save round-trip cannot clobber secrets**: `restore_redacted_config` (moved into `auth.rs` beside the redactor) merges `***REDACTED***` placeholders back from the on-disk config, section- and occurrence-aware (repeated `[[mcp.servers]]` env entries included); operator-changed values are kept, and an unmatched placeholder survives so `config_save` refuses the write instead of persisting the placeholder.
- **Sibling scan**: no HTTP config endpoint; `backends_json` is id/label/kind only; `/api/voice/config` is hotkey/autoplay; `/ops/usage` is a spend summary. Manifest push and public log/artifact/support-draft reads are pre-existing posture, not config/env. Residual: a secret hidden inside a non-secret-named string/array (password in a URL value, flag value in `args`) is not detected — keep secrets under secret-named keys.
- **Tests**: 6 new (MAIL_PASS regression with fake value, inline-table + comment secrets, multi-line masking, restore round-trip, operator-change/unmatched-placeholder, multi-line restore). Full `cargo test` green — lib 1021/0/6, bin 987/0/6, installer 25/0/0, integration+doctest 37 passed/1 ignored; total **2070 passed / 0 failed / 13 ignored**. BIN compiles; clippy `-D warnings` clean; validator green. Live check is John's after merge/install (440.3). Filed alongside at John's request: task 441 (low — desktop backend mislabeled Ollama; label should come from config with kind-derived fallback; not built here).

### Fixed (tasks 406–410 — Helix review M16–M20: Medium batch 4)

- **CRLF persona files parse correctly (task 406, M16)**: `split_frontmatter` (`src/persona.rs`) used `text.lines()` (which strips a trailing `\r` per line) but accumulated byte offsets as `line.len() + 1`, so on CRLF files the offset drifted by 1 per line and the body started mid-fence (stray `-\r\n`, as seen on `agents/loop-worker.md` in the Windows checkout). Now normalises `\r\n` → `\n` up front, so CRLF and LF parse identically. New test `crlf_frontmatter_parses_like_lf` (inline + dash-list + no-frontmatter CRLF forms).
- **Web UI error view reads the live error log (task 407, M17)**: `serve_error_log` read only `state.logging.error_log` (runtime-relative `logs/error_log.md`, dead — 1 line on the R630) while `log_to_file` writes to the HOME path via `error_log_path()` (`~/.helix/logs/error_log.md`). It now reads the canonical HOME path and creates it with an `[INIT]` line if missing; the `State` parameter is dropped (zero-arg async fn is a valid axum handler). `LoggingConfig.error_log` is retained as config surface; `clear_error_log` still clears both paths (runtime file is legacy/stale); the loop's own `check_error_logs` (reads both candidates) is untouched. New test `error_view_shows_written_errors` (writes a unique marker via `log_to_file`, asserts it appears in the served view).
- **Daemon diagnostics go through `log::`, not `println!` (task 408, M18)**: 146 `println!`/`eprintln!` sites across 87 files converted to `log::info!`/`debug!`/`warn!`/`error!` (level by message shape: lifecycle → info, per-message chatter → debug, warnings → warn, failures → error). This is NOT a blind convert-all — the task-265 policy (documented in `src/main.rs`) keeps `println!`/`eprintln!` for user-facing CLI output only (startup banner, "Using config file", ACP-mode messages, standalone-bin output, the TUI inspector, installer-shared helpers). Remaining production prints: **112**, all in the allowlisted CLI-output files (installer 60, main.rs 22, test_ollama 13, tui 10, chat_mcp_install 4, browser_install 2, documentation_updates 1). Enforced by the new `no_println_in_daemon_code` test in `src/lib.rs` (source scan, `#[cfg(test)]` spans and comments/strings stripped; fails on any print outside the allowlist, and on any change to the 112 baseline until it is deliberately updated). Output is now filterable via `RUST_LOG`. The reviewer's "255" count had drifted — measured production total before the change was 274 (199 `println!` + 77 `eprintln!`, counting only production code).
- **Auth token helpers deduplicated (task 409, M19)**: the review's "identical bodies" claim is stale — `require_web_token` and `require_okf_write_token` genuinely differ (the latter accepts the web token OR grok-cli's OKF `auth_token`, task 208 dual-token; deleting one would break grok-cli OKF writes). The real duplication was the Bearer-token extraction, copy-pasted in both. New shared `bearer_token(headers)` helper (handles `Bearer ` and lowercase `bearer `), used by both paths; no behaviour change. New tests: `bearer_token_extraction_shared_by_both_paths` and `okf_write_token_accepts_either_token` (web token → 200, okf token → 200, lowercase bearer with okf token → 200, wrong token → 401, no token → 401). **Pre-existing quirk, NOT changed (needs John's decision):** `http_token_ok("")` returns true (fail-open when no token configured), so in `require_okf_write_token` the web-token check passes ANY request when `web_token` is empty, even if `okf_token` is set — the OKF check is never reached. Fixing it is a security behaviour change beyond this dedupe task.
- **`agent-client-protocol` bumped 5.0.0 → 5.1.0 (task 410, M20)**: `Cargo.toml` now requires `>= 5.1.0`; `cargo update -p agent-client-protocol` resolved the lock to **5.6.1** (latest 5.x) + derive 5.6.1 + schema 1.22.0. Builds and tests clean on 5.6.1 (no API changes needed). **Windows Job Object follow-up (M5, task 395) still open**: the timeout path uses `child.kill()` on Windows; a real Job Object needs the `windows` crate.
- **Tests**: full `cargo test` green on the repo toolchain (stable 1.100.0) — lib **843 passed / 0 failed / 6 ignored**, bin helix **817/0/6**, bin installer **24/0/0**, all 10 integration targets green (35 passed), doctests **1/0/1**; total **1720 passed / 0 failed / 13 ignored** (baseline 1710 at `0638aeb` + 10 — the 5 new tests run in both lib and bin). `cargo fmt --all -- --check` clean; `cargo clippy --all-targets -- -D warnings` clean except the 3 known task-371 unused-dep warnings (`pulldown-cmark`, `tower-http`, `tracing-subscriber`). The installer bin test target needs the two untracked local stubs (task-262 caveat) — `config.toml` (copy of `example.config.toml`) + `.grok/docs/system_manifest_root.md` (409-byte stub); both are gitignored and were created in this worktree only for verification. Branch `ranger-helix-mediums-batch4`, not pushed, no PR opened.

### Fixed (task 388 — H18 CI red on PreRelese: fmt --check + clippy gates)

- **CI is green locally on both gates (task 388)**: the H18 workflow (`.github/workflows/ci.yml`) died at its first step on every run because the tree was never fmt-clean (`cargo fmt --all -- --check` exited 1 with 1802 diffs across 151 files), and behind that `cargo clippy --all-targets -- -D warnings` failed with 229 errors — so CI gave zero signal. Per John's middle-path decision: (A) whole-tree `cargo fmt --all` (150 files, +4080/−2042); (B) clippy mechanical pass (`cargo clippy --fix` + hand fixes, 129 errors cleared) plus targeted `#[allow]` on the 32 judgment-call sites. `cargo fmt --all -- --check` now exits 0 and `cargo clippy --all-targets -- -D warnings` exits 0.
- **What the clippy pass fixed**: `doc_lazy_continuation` 30 (blank `///` lines between lists and following paragraphs; three lines starting with `+` reworded so they no longer parse as list items), `type_complexity` 2 (`Subscriber`/`EmbedFn` aliases), `new_without_default` 3 (Default impls delegating to `new()` for Bus, VectorMemory, WorkflowGenome) + 1 more in the integration harness (`TestContext`), `empty_line_after_doc_comments` 3 (orphaned doc comments demoted to `//`), `manual_strip` 2, `unnecessary_sort_by` 2, `unnecessary_get_then_check` 1, `while_let_loop` 1, `match_like_matches_macro` 1, `manual_memcpy` 1, `needless_range_loop` 5, `assertions_on_constants` 7 (5 dead `assert!(true)` removed; 2 deliberate guards `#[allow]`ed) + 1 more in `reflection_planner_adapter_test.rs` (dead assert removed), `field_reassign_with_default` 8, `should_implement_trait` 1 (dead inherent `ScheduleConfig::default()` removed), `module_inception` 1 (`src/io/io.rs` renamed to `src/io/manager.rs`), `ptr_arg` 1 (`ssh_args` takes `&Path` instead of `&PathBuf`).
- **Targeted `#[allow]` (32 sites, deferred to task 389)**: `await_holding_lock` 27 — all in tests, every one holding the `test_env_lock()` guard across `.await` by design to serialize env-mutating tests (production code has zero such sites); the real fix is a test-infra refactor to a non-`MutexGuard` guard type. `too_many_arguments` 5 — `run_and_reply`, `call_ollama_tools`, `deliver_promoted_proposal`, `request_pr_open`, `walk_local_directory`; the real fix is bundling args into params structs. `-D warnings` stays in CI.
- **Tests**: full CI step order green locally on the repo toolchain (stable 1.100.0) with the task-262 stubs in place — fmt 0, clippy 0, `cargo test --all-targets` **1706 passed / 0 failed / 12 ignored** (lib 836/0/6, bin helix 811/0/6, bin installer 24/0/0, integration targets 35 passed), doctests **1/0/1**; combined **1707/0/13, baseline-exact**. The two task-262 stubs (`config.toml` copy of `example.config.toml` + `.grok/docs/system_manifest_root.md` 409-byte stub) are gitignored and were removed after verification. Branch `ranger-helix-task388` pushed to origin; no PR opened (Cobble jr opens it). Final proof is a green GitHub Actions CI run on PreRelese after John merges. Subtask 388.1 (confirm the failing step from the GitHub run log) was left pending — no Actions-log tooling in the sandbox; the local repro (1802 fmt diffs, 229 clippy errors, both reproduced on the unmodified tree) is conclusive.

### Fixed (task 384 — Helix review H8: shell denylist bypass via ;/&&/| command chaining)

- **Chained denied commands can no longer bypass the shell denylist (task 384, H8)**: `check_shell_argv0` (`src/tools/shell_security.rs`) only analysed the FIRST command's `argv[0]`, and the substring denylist does not cover the generalised cases (`rm -rf $HOME`, `dd of=/dev/<anything>`), so `echo ok; rm -rf $HOME` passed both layers and would have executed. New `split_command_segments` splits the command at unquoted `;`, `&`, `|`, and newline — respecting single quotes, double quotes, and backslash escapes, so a `;` inside `'...'` or `"..."` or after `\` is literal — and `validate_shell_command` now runs the `argv[0]` analysis on EVERY segment; the substring layer is unchanged (still whole-string). `&&`/`||`/`;;` yield empty segments between the doubled separator chars, which are harmless.
- **Tests**: 3 new tests, all written red-first — the chaining test was confirmed FAILING on the unhardened code (`echo ok; rm -rf $HOME` passed validation) and passes after. Cases covered: `;`, `&&`, `||`, `&`, `|` chaining of `rm -rf $HOME` / `${HOME}` / `dd of=/dev/vda`, newline-separated commands, and quoted/escaped separators (`echo 'a;b'`, `echo "x && y"`, `echo a\;b`) that must still split on the REAL separator; plus benign chaining (`echo a; echo b`, `ls && pwd`, `false || echo fallback`, `echo hi | grep hi`) and denied text inside quotes (`echo 'rm -rf $HOME'`) that must stay allowed. Full `cargo test` green on the repo toolchain (stable 1.100.0) — lib **835 passed / 0 failed / 6 ignored**, bin helix **810/0/6**, bin installer **24/0/0**, all integration targets green (35 passed), doctests **1/0/1**; total **1705 passed / 0 failed / 13 ignored** (baseline 1699/0/13 at `ba28cb2` + 6 — the 3 new tests run in both lib and bin). `rustfmt --check` on the touched file shows only the pre-existing diff at line 198; no new warnings. Note: the installer bin test target needs the two untracked local stubs (task-262 caveat) — `config.toml` (copy of `example.config.toml`) + `.grok/docs/system_manifest_root.md` (409-byte stub); both are gitignored and were created in this worktree only for the full-suite run. A full debug build tripped the workspace disk quota (EDQUOT) mid-compile; freed ~84G by deleting `target/` dirs of already-merged worktrees (h9/h12/h18/h3h4h5/h10h11/task375/task376/task376-jsonfix/m21persist). Known limits, out of scope: command substitution `$(...)` and backticks are NOT unpacked (pre-existing documented limit); subshell-wrapped denied commands (`(rm -rf $HOME)`) and `time`-prefixed commands are adjacent bypass classes for a follow-up. Branch `ranger-helix-h8` pushed to origin; no PR opened (John opens it). Live drill is John's after merge + pull + rebuild + restart (task 384.3): run `echo ok; rm -rf $HOME` through `run_shell` and confirm it is refused with the security-policy message instead of executing.

### Fixed (task 385 — Helix review H9: background children escape the shell timeout)

- **Drain-thread joins are now deadline-bounded in both shell execution paths (task 385, H9)**: `spawn_and_wait` (`src/tools/shell_tool.rs`) and `run_command_with_timeout` (`src/chat_command/executor.rs`) already put the child in its own process group and SIGKILL the group on timeout — but the drain threads were joined with an unbounded `join()`. A background child keeps the stdout pipe open, so `sleep 99999 &` (sh exits at once, the orphaned sleep inherits stdout) blocks the join forever and the shell timeout never fires; a `setsid`'d child escapes the group kill too, so the timeout path hangs the same way. New `join_drain` helper (both files, same shape as the evaluator's bounded `recv_timeout` drain from task 377/H10) polls `is_finished()` with a 2s grace after the child is reaped; on expiry the join is abandoned, the thread is detached (it stays blocked on the pipe read until the escaped child exits, then finishes harmlessly), and the call returns. Worst case is now timeout + 2s, never unbounded.
- **No behaviour change for well-behaved children**: exit codes, output, and truncation are identical — the drain only abandons when the pipe is still open 2s after reap, which a well-behaved child never does. Abandonment is surfaced, not silent: `run_shell` appends `[notice: a background child still holds the output pipes; output may be incomplete]`, and the chat-command path folds abandonment into the existing truncation flags so the reply renders `[truncated]`. Known limit (same as the H10 precedent): bytes already read into the abandoned thread's local buffer are dropped, so an abandoned stream comes back empty rather than partial.
- **Not in scope**: the Windows Job Object half of the spec — the non-Unix fallback (`child.kill()`) is unchanged; this fix is Unix-only and untestable on Windows here.
- **Tests**: full `cargo test` green on the repo toolchain (stable 1.100.0) — lib **825 passed / 0 failed / 6 ignored**, bin helix **800/0/6**, bin installer **24/0/0**, all integration targets green (35 passed), doctests **1/0/1**; total **1685 passed / 0 failed / 13 ignored** (baseline 1677 + 8 — the 4 new tests run in both lib and bin). New regression tests (2 per path): plain background child (`sleep 30 &` / `setsid sleep 30`, parent exits at once) and timeout-path escape (`setsid sleep 30 & sleep 30`, 2s timeout) — all 4 were confirmed FAILING on the unhardened code first (calls blocked until the orphaned sleep died on its own, 30.01s, past the 10s bound) and pass after the fix in 6.03s total. `rustfmt --check` on both touched files shows only pre-existing diffs; no new warnings (only the 2 known task-371 unused-import warnings in `unix_socket_test`). Note: the installer bin test target needs the two untracked local stubs (task-262 caveat) — `config.toml` (copy of `example.config.toml`) + `.grok/docs/system_manifest_root.md` (409-byte stub, copied from the bot-repo checkout); both are gitignored and were created in this worktree only for the full-suite run. Branch `ranger-helix-h9` pushed to origin; no PR opened (Cobble jr opens it). Live drill is John's after merge + pull + rebuild + restart (task 385.3): run `sleep 60 &` through `run_shell` with a short timeout and confirm it returns with the pipe-hold notice instead of hanging.

### Fixed (task 382 — task-376 follow-up: capture logger fails on doubled JSON from wire tools)

- **Hourly network-capture-log ticks no longer fail on the doubled MCP payload (task 382)**: every hourly tick since 2026-11-21 02:13 failed with "no usable network interface found (need one up, non-loopback, with IPv4)" and `logs/network_capture.log` was never created; the 5 nightly-review error lines (2026-11-21 06:30) were all this one failure at 02:13/03:13/04:14/05:15/06:15. Root cause, verified in source and live: mcp_wire's `tool_ok_json` returns the interfaces/capture data TWICE (compact JSON text block AND `structuredContent`), and Helix's `result_to_string` (`src/mcp_client/manager.rs`) concatenates both (pretty-printed structured content + text block, joined with newline), so the routine receives two JSON documents back-to-back. `pick_primary_interface` and `summarize_capture` (`src/network_capture.rs`) each did one strict `serde_json::from_str`, which fails on the second document ("trailing characters") and returns None/Err — the interfaces data itself was fine (ens18 up, 192.168.1.168, confirmed live via the hub). Fix, at the narrowest blast radius: new `parse_first_json` helper reads only the FIRST JSON value via a `serde_json` streaming deserializer and ignores anything after it, used by both parse sites. `result_to_string` is untouched (shared by all MCP callers). Same approach as task 343's `parse_wire_interfaces` fix, which hit the identical doubled payload on the network-map path.
- **Tests**: full `cargo test` green on the repo toolchain (stable 1.100.0) — lib **821 passed / 0 failed / 6 ignored**, bin helix **796/0/6**, bin installer **24/0/0**, all integration targets green (35 passed), doctests **1/0/1**; total **1677 passed / 0 failed / 13 ignored**. Baseline correction: the true pre-change total on this tree (7e9fee0) is 1673, not 1655 — the 1655 figure predates the M21 merge (PR #71), which is already in 7e9fee0; this change adds exactly +4 (the 2 new tests, each running in lib and bin). New regression tests `pick_primary_interface_ignores_trailing_doubled_json` and `summarize_capture_ignores_trailing_doubled_json` feed the live doubled shape (pretty JSON + newline + identical compact JSON, built the way `result_to_string` builds it) and were confirmed FAILING on the unhardened code first ("trailing characters at line 18 column 1" / `None` vs `Some("ens18")`) before the fix. Existing `pick_primary_interface_*` / `summarize_capture_*` tests still pass. `rustfmt --check` on `src/network_capture.rs` is clean. Only the 2 known task-371 unused-import warnings in `unix_socket_test`, no new warnings. Note: the installer bin test target needs the two untracked local stubs (task-262 caveat) — `config.toml` (copy of `example.config.toml`) + `.grok/docs/system_manifest_root.md` (409-byte stub, copied from the bot-repo checkout); both are gitignored and were created in this worktree only for the full-suite run. Not fixed here (separate follow-up, per the task): the self-improve fixer's `cargo test --lib` run times out after 60s while the full suite takes minutes, so it reverted twice on this same failure — the fixer can never validate a fix needing the full lib suite. Live drill is John's after merge + pull + rebuild + restart (task 382.4): wait one hourly tick and confirm `logs/network_capture.log` exists and grows; then confirm the 24h-summary report path.

### Fixed (tasks 377–379 — Helix review H10/H11 + M27: self-improve loop hardening)

- **Eval cargo runs are sandboxed to an allowlist env + a hard timeout (task 377, H10)**: the self-improve evaluator spawns `cargo test` in the worktree inheriting the full environment (including `GEMINI_API_KEY`), with network access and no timeout. New `harden_eval_command` (`src/self_improve/evaluator.rs`) does `env_clear()` then passes through only `PATH`, `CARGO_HOME`, `RUSTUP_HOME` when present in the parent env. New `run_command_with_timeout` runs the cargo command with piped output drained on reader threads (so a large output can never deadlock on a full pipe buffer), polls `try_wait`, and on a 30-minute deadline kills the direct cargo child, reaps it, and returns a `TimedOut` error — the eval then fails closed with a single failing TestResult (`cargo timed out after 30m (killed)`), never promoting the proposal and never stalling the loop. 30 minutes fits inside the default 60-minute cycle budget (`max_cycle_minutes`), leaving room for the second cargo run. The timeout kills the direct cargo child only; orphaned grandchildren are H9's scope (process-group kill). Out of scope: the full task-368 WASM/process sandbox (separate design task, stays pending).
- **Audit sensitive-path check can no longer be bypassed by spelling (task 378, H11)**: `sensitive_path_hit` compared raw strings, so `./src/security.rs`, `src//cpu/mod.rs`, and `src\tools\shell_tool.rs` all slipped past the exact-path list. New `normalize_audit_path` splits on both `/` and `\`, drops `.`/empty segments, resolves `..` lexically, and lowercases on Windows only (paths are case-sensitive on Linux). All checks now match on the normalised path; the raw spelling is only used in the reason string so John sees what was tried. A path that still escapes after normalisation (leading `..`) is flagged as an escaping path, fail-closed. New loop-gate protections: any touch of `src/self_improve/`, `tests/`, `agents/`, `build.rs`, `Cargo.toml`, `.cargo/`, or `.github/` needs human review — the loop can no longer edit its own evaluator/audit or the tests that grade it, so self-modification always routes to John (same D4 philosophy as `src/cpu/mod.rs` and `src/cron/registry.rs` already had).
- **Adversarial table tests (task 379, M27)**: `resolve_diff_path` and `validate_draft_path` now split segments on both `/` and `\` via a shared `path_segments` helper (on Linux, treating `\` as a separator is fail-closed — a file literally named `..\x` is rejected and no legitimate proposal names one), so the Windows bypasses `..\secret` and `.git\config` are rejected. New `diff_path_adversarial_spellings` table (7 rejected + 5 allowed) and backslash cases in `parse_rejects_unsafe_paths`; the H11 audit tests prove the bypass spellings now flag. All new tests were written red-first and confirmed failing on the unhardened code before the fix.
- **H3/H4/H5 CHANGELOG section restored (folded in per John's 2026-11-20 decision)**: the `### Fixed (tasks 372–374 — Helix review H3/H4/H5: Starlink retry batch)` section, lost in the PR #65 conflict resolution, is restored verbatim from Ranger commit `cba4cee` below (between the task-375 section and the H1/H2 section, newest-first).
- **Tests**: full `cargo +1.99 test` green — lib **810 passed / 0 failed / 6 ignored** (baseline 801 + 9 new), bin helix **785/0/6** (baseline 776 + 9), bin installer **24/0/0**, all integration targets green (35 passed), doctests **1/0/1**; total **1655 passed / 0 failed / 13 ignored** (baseline 1637 + 18 — the 9 new tests run in both lib and bin). New tests: 4 in `audit` (bypass spellings, loop-gate paths, prefix exactness, normalisation unit), 1 in `evaluator` (`diff_path_adversarial_spellings`), 4 in `evaluator` H10 (env allowlist unit + behavioral, timeout kill, fast-command output); the draft `parse_rejects_unsafe_paths` test gained backslash cases. `cargo +1.99 check --all-targets` exit 0 — only the 2 known task-371 unused-import warnings in `unix_socket_test`, no new warnings. New/edited lines are rustfmt-clean; the files' remaining `rustfmt --check` diffs are pre-existing (the tree is not fmt-clean). Branch `ranger-helix-h10h11-build` pushed to origin; no PR opened (Cobble jr opens it). Live drills are John's after merge + pull + rebuild + restart (tasks 377.3, 378.3): confirm a hung eval is killed at the timeout and fails closed, and a loop-gate touch is flagged needs-human-review with no PR opened.

### Added (task 376 — nightly network report: scheduled capture logger, 24h archive)

- **Hourly network capture log (task 376)**: new `src/network_capture.rs` + a seeded cron routine `network-capture-log` (`every 1h`, enabled by default) that runs an mcp_wire capture in-process and appends one compact summary line to `<runtime>/logs/network_capture.log`, which the loop's `read_log` can read back as `logs/network_capture.log` — so the nightly network report can now summarise the last 24h instead of a single live snapshot. The routine is a legacy in-process handler (empty `task`, like support-mail-watch/chat-command-watch): no LLM is spawned to poll. The cron `load_or_seed` merge carries the seed to deployments seeded by an older binary without touching John's choices.
- **Capture path (existing, not a new shell)**: each tick calls `mcp__wire__interfaces` first and picks the primary interface (first non-loopback interface that is up and has an IPv4 address, preferring a LAN-range IPv4 192.168/10/172.16-31 over a tunnel/VPN interface), then calls `mcp__wire__capture` `{interface, count 50, duration_secs 10}` (10s sample). Both go through the existing `mcp_client::try_execute` path on a blocking thread with a timeout (60s capture / 30s interfaces). Read-only (observes traffic, modifies nothing) and fail-soft: any failure (MCP disabled, no wire server, no usable interface, capture timeout/error, unparseable JSON, append failure) logs a warning to the error log and the tick ends; a missed capture appends nothing, so the archive holds only real samples and gaps in the timestamps are visible to the report.
- **Line format (one compact line per capture, ~60 chars, whitespace-split parseable)**: `2026-11-21T05:00:00 ens18 pkts=14 retr=0 rst=0 dupack=0 ooo=0` (local ISO timestamp, interface, packets, retransmissions, RSTs, duplicate ACKs, out-of-order segments — all counted from the packet Info column). **Honest limit, not hidden**: true interface error/drop counters are NOT available from the wire tools (the `interfaces` tool returns no statistics — confirmed; the 17:46 test caveat) — the line records only what a live capture can observe and fabricates no error/drop numbers. Retention: cap 48 lines (48h at hourly cadence); on append the oldest lines are dropped and the last 48 kept. The file stays ~3KB, so `read_log`'s 2000-char tail covers ~33 lines (>24h). `docs/chat-command-loop.md` §7 documents the log.
- **Bin-crate note (found by the full suite, not the lib run)**: `src/main.rs` (the `helix` binary) declares its own `mod` list and did not have `mod network_capture;`, so the bin target failed to compile (`cannot find network_capture in the crate root`) even though the lib was green. Added the declaration to `src/main.rs` alongside the `lib.rs` one. A fix is not green on lib tests alone — the BIN target must compile too.
- **Tests**: full `cargo +1.99 test` green — lib **801 passed / 0 failed / 6 ignored** (baseline 786 + 15 new), bin helix **776/0/6** (baseline 761 + 15), bin installer **24/0/0**, all integration targets green (35 passed), doctests **1/0/1**; total **1637 passed / 0 failed / 13 ignored** (baseline 1607 + 30 — the 15 new tests run in both lib and bin). New tests: 11 in `network_capture` (summarise/parse, interface picking incl. LAN-over-tunnel preference, line format, append + 48-line cap), 2 in `cron::registry` (seed exists/enabled/hourly, merge into a pre-existing file), 2 in `cpu` (routine appends a line with the right counts via stubbed wire tools; routine fails soft with no MCP — no line, no panic). `cargo +1.99 check --all-targets` exit 0 — only the 2 known task-371 unused-import warnings in `unix_socket_test`, no new warnings. New file is rustfmt-clean; the other touched files' remaining `rustfmt --check` diffs are pre-existing. Branch `ranger-helix-task376-build` pushed to origin; no PR opened (Cobble jr opens it). Live drill is John's after merge + pull + rebuild + restart (task 376.3): confirm `logs/network_capture.log` accumulates one line per hour over several hours, then send a `!` llm task (scope read) for the nightly network report via the hub command room and confirm Helix returns a report summarising the last 24h from the log, not a single live capture.

### Fixed (task 375 — nightly network report: chat-command loop can now reach the wire tools)

- **Chat-command loop read tasks now include the mcp_wire tools (task 375)**: new `WIRE_READ_TOOLS` (`src/chat_command/task_handler.rs`) — `mcp__wire__capture`, `mcp__wire__interfaces`, `mcp__wire__analyze_pcap` — chained into `allowlist_for` alongside the Gmail read tools, so the loop's `chat-task-read` role file carries them and `verify_toolset` accepts a filtered set containing them. Before this, a loop task had no network tool at all and could only refuse network questions — the nightly network report failed every 05:00 run with "I do not have access to the continuous monitoring data". The tool names are confirmed in-repo: `mcp__wire__interfaces` is called directly by `tools::file_tools` (`create_network_map`, `own_lan_ips`), and the upstream names are the task-332 `how: "mcp"` allowlist in `mcp_handler::read_tools_for`. All three are read-only (they observe traffic or files, modify no state). Best-effort like Gmail: if the wire server is not configured they are simply not advertised and the filter drops them, so a read task still verifies and runs. No `write:chat` scope was added — the report still comes back to the command room and Cobble jr relays it. `docs/chat-command-loop.md` read-task tool list updated to match.
- **Approach chosen (375.1)**: approach (B) over (A). There is no continuous-monitor component in the source (no `continuous`/`network_monitor` code at all) — the Nov 17 "monitor" is an LLM sub-agent, not a daemon, with no persistence mechanism to modify — so (A) ("have the monitor write summaries to a file") has nothing to hook into. (B) is the minimal correct fix: it removes the refusal and lets the loop produce a real, data-grounded report from a live capture + interfaces.
- **Known limit (not hidden)**: (B) gives live observability, not 24h of history. No 24h archive exists anywhere — the Nov 17 monitor never persisted, and no code runs captures on a schedule. A report built after this fix is grounded in live data (a fresh capture + interfaces), not a 24h archive. True 24h history needs a scheduled capture logger that appends summaries to a file `read_log` can read — filed as follow-up task 376 (pending, depends on 375).
- **Tests**: full `cargo +1.99 test` green — lib **786 passed / 0 failed / 6 ignored** (baseline 785 + 1 new test), bin helix **761/0/6** (baseline 760 + 1, same test runs in the bin target), bin installer **24/0/0**, all integration targets green (35 passed), doctests **1/0/1**; total **1607 passed / 0 failed / 13 ignored** (baseline 1605 + 2). New test `read_allowlist_wire_tools_are_read_only_and_verify` (wire tools present in the read allowlist, claimed by no write scope, `verify_toolset` accepts a filtered set with and without them); `read_allowlist_has_no_write_tools` extended to assert the wire tools. `cargo +1.99 check --all-targets` exit 0 — only the 2 known task-371 unused-import warnings in `unix_socket_test`, no new warnings. Edited lines are rustfmt-clean; the file's remaining `rustfmt --check` diffs are pre-existing (the original file at 1b5da1a already has 10). Branch `ranger-helix-task375-build` pushed to origin; no PR opened (Cobble jr opens it). Live drill is John's after merge + pull + rebuild + restart: send a `!` llm task (scope read) for the nightly network report via the hub command room and confirm Helix returns a real report, not an access refusal.

### Fixed (tasks 372–374 — Helix review H3/H4/H5: Starlink retry batch)

- **Shared retry helper (task 372, H3)**: new `src/io/retry.rs` — one `retry_with_backoff` helper for the whole tree: jittered exponential backoff (~2 s rising to a 60 s cap, ~5 attempts), `Retry-After` honoured on 429/503, fail-fast on every other 4xx, network/timeout errors retryable. `RetryPolicy` (attempt budget + backoff shape), `RetryError::Retryable{source, delay}` / `Fatal`, an async driver (tokio sleep) and a sync driver (`std::thread::sleep`, for IMAP). Wired into the Ollama + Gemini per-round calls, `call_gemini` (single-shot, used by `call_gemini_direct` + `call_gemini_sync`), the OKF fetcher (`fetch_manifest` / `fetch_knowledge` / `health_check`; a 304 is a valid response for conditional requests, not an error), and the IMAP connect (sync retry of TCP connect + TLS handshake — the login itself is NOT retried, so a bad-password failure cannot lock the account). The old fixed delays are gone: Ollama's 2.5 s and Gemini's 2 s-then-4 s (~5–6 s total) now survive a real Starlink drop. (L5's orphan backoff in `keepalive.rs` needed no work here — PR #49 already declared and wired that module.)
- **No more whole-loop replays (task 373, H4)**: the retry now happens per HTTP call INSIDE the tool loop, not around the loop as a whole. `call_ollama_tools` and `call_gemini_tools` each wrap a round's POST (send + status check) in the shared helper; the bus handlers (`handle_ollama_message`, `handle_gemini_bus_message`) are now a single attempt — the outer `for attempt in 1..=MAX_RETRIES` loops and the per-handler `MAX_RETRIES` / `RETRY_DELAY_MS` constants are removed. A failure in round 3 used to replay rounds 1–2, duplicating `send_email` / `write_note` side effects, re-billing Gemini, and re-streaming tokens the UI already showed; now only the failed HTTP call is retried. The body parse stays outside the per-round retry (a parse error is deterministic), and a mid-stream failure is not retried (replaying would duplicate already-streamed tokens).
- **IMAP + SSH2 timeouts (task 374, H5)**: `imap_connect` now uses a `tcp_connect_timeout` helper (resolves via `ToSocketAddrs`, tries each address with `TcpStream::connect_timeout`, 10 s) instead of a bare `TcpStream::connect` that could hang indefinitely on a dead route. `walk_ssh_directory` calls `sess.set_timeout(30_000)` right after `Session::new` (before handshake) and bounds its TCP connect at 10 s. Note: the `ssh` feature is not in the default features, so the SSH2 path is verified with `cargo check --features ssh`, not the default suite.
- **Tests**: retry-helper unit tests (`exponential_backoff_doubles_to_the_60s_cap`, `backoff_delay_stays_within_jitter_bounds_and_cap`, `retry_after_seconds_header_is_honoured_and_capped`, `delay_for_response_prefers_retry_after_over_backoff`, `retryable_statuses_are_429_503_and_5xx_only`, async + sync driver retry/fatal/exhaustion); H4 regression test `gemini_tool_loop_transient_503_does_not_replay_tool_calls` (mockito: round 1 returns a `spawn_subagent` functionCall, round 2 first returns 503, round 2 retry returns final text — asserts the tool loop completes AND the `spawn_subagent` tool_call bus message appears exactly once); H5 tests `tcp_connect_timeout_fails_fast_on_refused_port` (closed loopback port, must fail promptly not hang) and `tcp_connect_timeout_reaches_a_listening_socket` (loopback, must succeed). A true blackhole test is not possible in the sandbox (its proxy accepts outbound public IPs instantly; private IPs fail fast with EPERM), so the live blackhole behaviour is a drill for the R630 — the timeout itself is std's `connect_timeout`. Branch `ranger-helix-h3h4h5` pushed to origin; no PR opened (John opens it).

### Fixed (tasks 369–370 — WebSocket hardening, review H1+H2: Origin check + UI auth on connect)

- **WebSocket upgrades now require a same-origin Origin (task 369, review H1)**: `ws_handler` (`src/io/web_server/mod.rs`) rejects upgrades whose `Origin` header doesn't match the request `Host` (same host, same effective port, case-insensitive host) with 403. Browsers always send `Origin` on a WS upgrade, so a malicious page can no longer open `wss://<host>:8443/ws` from the victim's browser once the self-signed cert is accepted. Non-browser clients send no `Origin` and are still allowed. `null` and malformed values are rejected. The `chat` arm's auth status is untouched — the ungated `chat` arm is John's decided product choice. New helper `ws_origin_allowed` (unit-testable) + live WS test (`ws_origin_check_rejects_cross_origin`: cross-origin 403, same-origin connects) + unit tests (`ws_origin_allowed_cases`). Fixed a test-harness race found by the full suite: `ws_auth_test_state` now takes a per-test tag — the pid-based temp paths were shared by the two WS tests running in parallel, so one test's cleanup deleted the other's config mid-run.
- **Bundled UI now authenticates its WebSocket on connect (task 370, review H2)**: new `wsAuth()` (`src/io/web_server/static/index.html`) sends `{"type":"auth","token": opsToken}` whenever the socket is open and a token is stashed (the `helix_ops_token` sessionStorage value `opsFetch` already uses). Called in `ws.onopen` (after the `routines_list` send) and in `opsFetch` right after a token is stashed from a 401 prompt, so the live socket picks the token up without waiting for a reconnect. The `auth_status` reply is handled in `handleMessage`: on error the stale token is cleared so the next gated action re-prompts instead of failing silently forever. No token prompt on page load — automatic paths still never pop a dialog. On successful auth the server pushes the full (unredacted) config, so the config editor gets real values. Server side unchanged; the existing `ws_mutating_arms_require_auth` test covers the auth flow. Frontend JS validated with `node --check`.
- **Version bump (John's add-on)**: `Cargo.toml` `1.0.1-pre` → `1.0.2-pre` (Cargo.lock updated); UI bundle version `2026-06-10-v2.3.0` → `2026-11-18-v2.3.1` in the two hardcoded spots (HTML comment + brand span). The dynamic bundle version and CSS `.version` selectors are untouched; the Cargo version flows to `a2a_handler.rs` / `unix_socket.rs` via `env!("CARGO_PKG_VERSION")` automatically.
- **Tests**: full `cargo +1.99 test` green — lib **775 passed / 0 failed / 6 ignored** (baseline 773 + 2 new Origin tests), bin helix **750/0/6**, bin installer **24/0/0**, all integration targets green (evals 10, harness 12, okf 3, planner 3, reflection 1+2, runtime 1+1, ssh 1, unix_socket 1), doctests **1/0/1**; total **1585 passed / 0 failed**. `cargo +1.99 check --all-targets` exit 0. Note: the default `stable` toolchain lost its `rustc` component in a 1.100.0 update mid-run (2026-11-18 05:33 UTC), so verification used the 1.99 toolchain, which matches the project's `rust-version = "1.99.0"`. Branch `ranger-helix-h1h2` pushed to origin; no PR opened (Cobble jr opens it). Live drill is John's after merge: open the UI with a token set and confirm config_save/routine edit/slash_cmd work without re-prompting.

### Fixed (tasks 343–347 — full network map: doubled-MCP parse fix + gateway/ARP/sweep/hostnames/render)

- **Network map no longer fails on the doubled MCP payload** (task 343, live failure 2026-11-15 17:41 EST, desktop backend): `parse_wire_interfaces` (`src/tools/file_tools.rs`) did one strict `serde_json::from_str` and failed on trailing characters, because mcp-wire's `tool_ok_json` returns the interfaces data TWICE (compact JSON text block AND `structuredContent`) and the bot's `result_to_string` (`src/mcp_client/manager.rs`) concatenates both (pretty-printed structured content + text block, joined with newline). The parser now reads the FIRST JSON document via a `serde_json` streaming deserializer and ignores anything after it. The fix belongs in the parser, not in `result_to_string` (other tools rely on its shape) and not in mcp-wire alone (the bot must tolerate any MCP server that returns both text + structuredContent). New regression test `create_network_map_tolerates_doubled_mcp_payload` feeds the live doubled shape (pretty + newline + compact) through the parser and the tool; the old strict parse fails it. The existing single-document test still passes.
- **Gateway detection + ARP discovery, read-only** (task 344): new `src/tools/network_discovery.rs` — `discover()` returns a structured `NetworkDiscovery` (default gateway + ARP entries). Gateway from `/proc/net/route` (destination 00000000 row, hex little-endian gateway, e.g. `0101A8C0` → 192.168.1.1), falling back to `ip route show default` (direct exec, argv only, no shell) only if `/proc` is unreadable. ARP from `/proc/net/arp` (IP + MAC + interface + flags); incomplete-MAC (`00:00:00:00:00:00`) and loopback entries skipped. No shell, no network traffic, no config change. New tests with canned `/proc` fixtures.
- **Bounded ICMP ping sweep** (task 345, John's approval 2026-11-15 17:46 EST): `ping_sweep_subnet` sweeps the gateway /24 (.1–.254), ICMP echo only, 32-way concurrency, 1s per-host timeout, one re-ping on failure, ~16s worst-case wall (under the 30s cap). No port scanning, no service probing. Native raw ICMP would need `CAP_NET_RAW`, which Helix (non-root `cobble`) lacks, so the sweep runs the `ping` binary by direct exec (argv only, no shell, IPs generated from our own /24 — no user-controlled input); the binary carries the file caps for raw sockets. Sweep runs only when the map tool is called, never on a timer. The prober is injectable (`ping_sweep_ips(ips, probe)`) so unit tests use a fake; the real-binary test is `#[ignore]`d (the sandbox blocks raw sockets: `SOCK_RAW: Operation not permitted` — run on the R630 with `cargo test -- --ignored`). Dedupe against ARP happens in the 347 aggregation (one node per IP).
- **Best-effort hostname resolution** (task 346): `resolve_hostname` tries reverse DNS (`getent hosts`, 3s timeout), then mDNS (`avahi-resolve-address`, runtime-probed), then NetBIOS (`nmblookup -A`, runtime-probed); every failure returns None and the host still renders with IP + MAC. `resolve_hostnames` resolves each IP once (the map is the cache), 16-way parallel. New tests: 127.0.0.1 → `localhost`; TEST-NET 192.0.2.123 → None without error; missing avahi/nmblookup binaries degrade to None.
- **Full network map tool** (task 347): new `create_full_network_map(title?)` tool (`src/tools/file_tools.rs`, registered in `src/tools/mod.rs` dispatch + `static_tool_definitions()`): gateway + ARP (344) → ping sweep (345) → hostnames (346) → merge into one node list (dedupe by IP; a host found by ARP and ping is one node with both tags) → hierarchical SVG via `render_full_network_map_svg` (gateway/Starlink router as the root node at the top, Helix highlighted as "this machine" on its own row, devices in a 3-per-row grid with IP, MAC, hostname and discovery tags `arp` / `ping` / `configured`). Known-config hosts (.149 Ollama server, .196 desktop) are shown with a `configured` tag even when they answer neither (skipped only on a different /24). Reuses the task-335 artifact writer and the task-337 card — no new serving/UI work, but the artifact bus allowlist in `publish_artifact_if_saved` (`src/io/ollama/mod.rs`) had to gain `create_full_network_map` or the card would never render (caught by reading the allowlist before testing). `create_network_map` (interfaces-only) is unchanged. Footer states the limits: silent hosts are invisible, other subnets/VLANs are not shown, the Starlink dish is upstream of the router (a note only). New tests incl. `render_full_network_map_shows_gateway_helix_and_tags` (canned discovery input) and the registration test asserting the schema tells the model when to use full vs interfaces-only.
- **Tests**: `cargo test --lib` **703 passed / 0 failed / 5 ignored** (baseline 687 on current PreRelese + 16 new tests). `cargo build` clean, exit 0, zero warnings. `cargo test --doc` **1 passed / 0 failed / 1 ignored**. Full `cargo test` (all targets) green on the confirming run: lib 703/0/5, bin 688/0/5, all integration targets green. Two flakes seen along the way, both pre-existing and unrelated to this change: the known keepalive env-var race (`test_read_preload_flag_false` / `test_read_keep_alive_secs_zero_disables`, fails intermittently in parallel runs, passes in isolation) and a test-helper race in `remove_artifact` (fixed here — see below). Branch `ranger-full-network-map` pushed to origin; no PR opened (Cobble jr opens it). Live drill is task 348 (after merge + pull + restart): ask Helix for a full network map starting at the Starlink router and confirm the gateway + discovered devices render.
- **Test-helper race fixed** (found by the full suite, not the targeted runs): `remove_artifact` (`src/tools/file_tools.rs`, test code only) removed the shared `artifacts/` directory after deleting its file. In parallel runs another artifact test's `create_dir_all` + `fs::write` could straddle the removal, failing the write with ENOENT (`Error saving artifact ... No such file or directory`) — that is what killed `create_artifact_writes_file_and_returns_url` and `create_artifact_second_same_minute_does_not_overwrite` once each in the bin target. The helper now removes only the file; the empty gitignored dir stays (same as `logs/`). No production code touched.

### Fixed (tasks 350–357 + 360 — Helix mini-browser: headless Firefox over WebDriver BiDi)

- **Engine/driver (task 350)**: thirtyfour **0.38.3** pinned in `Cargo.toml` with features `["bidi", "manager"]` — `WebDriver::managed` auto-downloads the matching geckodriver and caches it in `~/.cache/thirtyfour/drivers`; no hand-rolled driver download or version pinning. Firefox pinned **159** (current stable, Nov 2026), minimum **141** (BiDi requires it — CDP is gone). Headless. Async throughout; the sync tool boundary uses the `bridge()` pattern (dedicated `helix-browser` runtime, `block_in_place` inside an ambient runtime — same pattern as mcp_client).
- **Session module + BiDi seam (task 351)**: new `src/io/browser/` — `bidi.rs` (the thin seam: ALL BiDi usage lives there; the rest of the module talks to the seam, never to thirtyfour's BiDi types directly), `session.rs` (`BrowserDriver` trait + `RealDriver` + `FakeDriver`, `BrowserSession` with start/stop/restart lifecycle), `tool.rs`, `mod.rs` (config path, dedicated runtime, session manager, sync entry points). Single-session rule: `session.end` on shutdown; a refused session means restart Firefox, never retry the same session. BiDi-first with classic fallback: a failed BiDi command falls back to the classic WebDriver equivalent on the same session and logs it. `[browser]` config (`src/config/browser.rs`, serde via `load_section`): enabled (default false, fail-closed), firefox_binary, profile_dir, headless (default true), geckodriver_url, action_timeout_secs (30), screenshot_max_bytes (512000), allowed_hosts (default Google + localhost, exact-or-dot-suffix), gmail_token_path. `host_allowed()` requires http(s).
- **LLM tool surface (task 352)**: one `browser` tool with an `action` parameter (navigate/click/type/key/screenshot/get_text/current_url/back/evaluate/gmail_oauth/gmail_oauth_check/restart/status) — dispatch arm + schema in `src/tools/mod.rs`, listed in `list_tools()`. click/type take a CSS `selector` OR x/y coordinates (the coordinate form clicks to focus, then types — same form the 2FA box uses); `key` presses a named key. `screenshot` saves to `artifacts/browser-YYYYMMDD-HHMMSS[-2..-5].png` and returns the path. `evaluate` refuses any script mentioning "password"; `get_text` strips password fields, script/style/noscript from a detached clone before returning text.
- **Firefox Sync profile (task 353)**: the browser loads the profile dir from `[browser] profile_dir` (John's copied `*.default-release`, perms 0700 — his step, not the installer's, never committed or backed up). The tool never returns password field contents or Sync credentials (see the `evaluate`/`get_text` guards above).
- **Gmail OAuth wiring (task 354)**: `gmail_oauth` probes `mcp__google__gmail_search` (in:inbox, max 1); if it already works it reports the token valid, else it extracts the Google consent URL (`accounts.google.com/o/oauth2/v2/auth...`) for the browser to navigate to. `gmail_oauth_check` reads the token file (tolerant scope/expiry parsing: `scope` string or `scopes` array, `expiry` RFC3339 or `expires_at` unix secs, refresh_token presence) then runs a live search. The redirect lands on R630 `localhost:<random-port>` where google-mcp listens — the random port stops mattering once the browser is local.
- **Minimal 2FA affordance (task 355, REQUIRED in core)**: token-gated `GET /browser/screenshot` (PNG) + `POST /browser/input` (JSON {kind: click|type|key, x, y, text, key}; coords 0..=10000, text ≤500 chars, key via the BiDi key map) on the protected router (`require_web_token`, same as /ops/*); 401 without a token, 503 when the browser is unavailable, 400 on validation errors. Minimal "Browser 2FA" box in the ops area of `index.html` (Screenshot button + `<img>`, x/y + Click, text + Type, key + Key, reusing `opsFetch`); JS validated with `node --check`. This is a one-shot screenshot + input, NOT the task-358 live-view pane. A WebAuthn security-key challenge cannot be completed on the R630 (John's YubiKey is on Windows) — the flow uses a remote-completable method (Google prompt on his phone, or an authenticator-app code typed via the box).
- **R630 install docs (task 356)**: `docs/mini-browser-install.md` — the exact manual steps the installer encodes (Ubuntu check, Mozilla APT repo + pin + `apt install firefox`, snap removal, profile copy with 0700, `[browser]` in the live config, restart, headless navigation smoke test) plus "what if it fails" (snap by mistake, geckodriver download blocked, profile lock file, 2FA challenge, stale google-mcp client secret).
- **Live drill (task 357)**: John's side after merge — the drill is defined in the task (merge + pull + rebuild + restart; run the OAuth flow end to end with the phone-prompt/authenticator 2FA, no SSH tunnel; confirm `gmail_search` works and the session stays usable for a second navigation). Not run in this branch: no Firefox on the sandbox, and the OAuth flow needs John's 2FA confirmation + the new google-mcp client secret (ending hhdr) in the live config.
- **Installer (task 360)**: `src/browser_install.rs` (lib module, so it tests through the lib — the installer binary is blocked by task 262 on a fresh checkout) + hook in `src/bin/installer.rs` after the chat-mcp hook, inside the same privileged (sudo re-exec) section — no separate privilege step. Checks `firefox --version` (min 141, target 159) + snap detection (`snap list firefox` or a binary under /snap); if missing/a snap/below 141, adds the Mozilla APT repo (key via curl, fallback wget; sources list + pin, idempotent) and `apt install firefox` — never the snap. Geckodriver: NOT hand-downloaded; thirtyfour 0.38 exposes no download-only API (`ensure_driver` is private — verified in the crate source), so the installer ensures the manager cache dir exists and the installer chowns it to the runtime user; the first launch downloads geckodriver. Ensures the `[browser]` section in the live config (append-if-missing, backup first, never overwrite). Creates profile + cache dirs; ownership is the installer's job (same `set_ownership` pattern as 295). Fail-soft: a Firefox install failure warns loudly and the install continues — Helix works without the browser. The hook never touches John's personal Firefox profile. `example.config.toml` gains a commented `[browser]` section (the pre-existing merge-conflict markers in the [support] area are untouched — out of scope).
- **Fixes found while wiring**: the `browser` tool schema advertised x/y click/type but the session dispatch required a CSS `selector` — the dispatch now accepts either form (new tests `act_click_type_key_coordinate_forms`); the BiDi `with_seam` closure helper could not express the seam borrow on stable Rust (HRTB + captured `&str` args) and was replaced by inline guard blocks; `thirtyfour::bidi::ids` is private — the public path is `thirtyfour::bidi::BrowsingContextId`.
- **Tests**: `cargo test --lib` **729 passed / 0 failed / 5 ignored** (baseline 703 on current PreRelese + 26 new browser tests); `cargo test --bin helix` **704 passed / 0 failed / 5 ignored** (baseline 688 + 16); installer bin **24 passed / 0 failed** (baseline 14 + 10 browser_install tests); all integration targets green (evals 10, harness 12, okf 3, planner 3, reflection 1+2, runtime 1+1, ssh 1, unix_socket 1); `cargo test --doc` **1 passed / 0 failed / 1 ignored**; `cargo build` clean, zero warnings; full `cargo test` exit 0. One run hit the known pre-existing keepalive env-var race flake (`test_read_preload_flag_false_uppercase`) — passes in isolation, unrelated. Frontend JS validated with `node --check` on the extracted script. Branch `ranger-helix-minibrowser` pushed to origin; no PR opened (Cobble jr opens it). **Not exercised live**: no Firefox/geckodriver in the sandbox, so the real-browser test is `#[ignore]`d — run `cargo test -- --ignored browser_real_smoke` on the R630 after the install; the Gmail OAuth flow and the 2FA box are John's drill (357) after merge.

### Fixed (tasks 335–338 — Helix artifacts: LLM can output charts, graphs, and files)

- **LLM can now create files the user can see and download** (task 335): new `create_artifact(kind, title, content)` tool (`src/tools/file_tools.rs`) — one generic tool with a `kind` parameter (html | svg | mermaid | markdown | csv | text), following the `write_note` precedent (CWD-relative dir + `sanitise_filename`). Writes to `artifacts/{sanitised-title}-{YYYYMMDD-HHMM}.{ext}`; 512 KB cap rejects over-cap content (never truncates); a same-title/same-minute collision gets a `-2`/`-3` suffix instead of silently overwriting. Returns `✅ Artifact saved: /artifacts/<file> (kind, N bytes)` — that exact string is the contract the Ollama loop parses. Registered in `static_tool_definitions()` + `execute()` dispatch (`src/tools/mod.rs`); no separate create_chart/create_diagram tools (duplicated plumbing, per Surveyor).
- **Artifact success publishes a bus message the UI renders** (task 335): `call_ollama_tools` (`src/io/ollama/mod.rs`) now calls `publish_artifact_if_saved` after every tool execution — a no-op unless the tool is `create_artifact`/`create_network_map` and the result matches the saved-string shape. Publishes `{type:"artifact", url, kind, title}` to `web_interface` with `from` = the backend tag (`ollama_server`/`ollama_desktop`), threaded from the chat handler through `call_ollama`. The same helper is called from the Gemini loop (`src/io/llm_gemini/mod.rs`, `from: "gemini"`) so cards render on that backend too. The model's text reply is untouched; the card is additive. New tests `parse_artifact_saved_extracts_url_and_kind`, `parse_artifact_saved_rejects_non_artifact_results`.
- **Artifacts are served over HTTP** (task 336): `GET /artifacts/{name}` on the public router (`src/io/web_server/mod.rs`, same posture as the `/logs/*` reads — artifacts are outputs of ungated chat turns). Handler canonicalizes under `artifacts/`, rejects bare-filename violations (`..`, `/`, `\`, NUL, `"`) with 400, symlink escapes with 400, missing files with 404. Content-Type by extension (html, svg, md, csv, txt, json, png; anything else `application/octet-stream` + attachment). No POST/upload — writes happen only server-side via the tool. New tests `serve_artifact_serves_file_with_content_type` (roundtrip: file written by `create_artifact`, served byte-identical), `serve_artifact_rejects_symlink_escape`.
- **Web UI renders artifact cards inline** (task 337): new `artifact` arm in `bridge_out_message` stamps `backend` via `backend_display_name` (same rule as `llm_output`; empty url dropped, no in-flight retire). Frontend `appendArtifact(msg)` (`src/io/web_server/static/index.html`, wired in `handleMessage`) renders html in a script-less `<iframe sandbox="">`, svg as `<img>`, md/csv/text as a download link + `<details>` preview of the first 40 lines, plus Download/Open links on every card. textContent/createElement/setAttribute only — no innerHTML anywhere; the URL must start with `/artifacts/`. Reuses the existing `message agent-bubble` styling (no new CSS class needed). New test `bridge_tags_artifact_with_backend`.
- **One-call network map** (task 338): new `create_network_map(title?)` tool — dedicated because gemma4:e4b is weak at multi-step tool composition (task 334). Fetches mcp_wire `interfaces` server-side (`try_execute("mcp__wire__interfaces")`, error if the wire server is unavailable) and renders a standalone dark-theme SVG (920px, one card per interface: name + operstate dot, description, MAC · MTU · speed · link label, addresses) via `render_network_map_svg`, writing through the same `write_artifact_file` writer — no duplicated file-writing code. Footer notes the known LAN hosts from Helix config (.149 Ollama server, .196 desktop) as "not discovered" and states the limit: interfaces only — other LAN hosts, traffic flows, and live hosts need wire `capture` (task 341). All interpolated text XML-escaped. New tests incl. `create_network_map_renders_wire_interfaces` (canned 3-interface JSON), `create_network_map_reports_wire_unavailable`, `render_network_map_svg_escapes_xml`.
- **Tests**: `cargo test --lib` **687 passed / 0 failed / 4 ignored** (baseline 671 on current PreRelese + 16 new tests). `cargo build` clean, exit 0. `cargo test --doc` **1 passed / 0 failed / 1 ignored**. Frontend JS validated with `node --check` on the extracted script. Branch `ranger-helix-artifacts` pushed to origin; no PR opened (Cobble jr opens it). Live drill is task 339 (after merge + pull + restart): ask Helix for a network map and confirm the card renders; confirm a plain `create_artifact` HTML chart renders sandboxed.

### Fixed (task 334 — Ollama tool-calling failure on desktop backend)

- **Streaming reader no longer drops tool calls from non-final lines** (task 334): `read_streaming_response` (`src/io/ollama/mod.rs`) only captured `tool_calls` from the final `done: true` NDJSON line. Some models emit the tool call in a non-final streaming line; those calls were silently dropped, and the loop then saw empty content + no tool calls — exactly the live failure (`Ollama returned an empty content field` on every Gmail question from the desktop backend, 2026-11-14). New `extract_tool_calls()` helper is now called on every streamed line and on the trailing partial line; later lines overwrite earlier ones, so the final line still wins when it carries the call. New test `extract_tool_calls_finds_non_final_line_call`.
- **Empty-content failures are diagnosable now** (task 334): when the model returns no content and no tool calls, `call_ollama_tools` now `warn!`-logs the raw model message (truncated to 500 chars) before returning the error. The old code discarded the reply, so a live failure could not be told apart from a truly-empty reply, a `thinking`-only reply, or a malformed tool call. Next live failure will show what the model actually returned.
- **Measured, not guessed** (task 334): the tool payload sent to Ollama on every turn is 25 static tools / 10,979 bytes with ZERO `additionalProperties` / `$schema` / `anyOf` — the static schemas are clean and small, so the static payload is not the cause. The live payload adds MCP tools (google/chat/wire/mail) whose raw schemars schemas DO carry `additionalProperties: false` (chat-mcp all 5 tools, mcp-wire old binary 3 tools, google-mcp schemars-derived), passed to Ollama unsanitized — but plain chat (`3+9` -> `12`) works with the IDENTICAL full payload, so the failure is in tool-call generation, not payload parsing. No Ollama schema sanitizer was forced in (unproven for this cause) and no model was swapped (John's call). Most likely a gemma4:e4b tool-calling capability limitation; the server-backend test (gpt-oss-20b, same code path) is the decider. New test `static_tool_payload_is_small_and_clean` guards the static payload.
- **Tests**: `cargo test --lib` **671 passed / 0 failed / 4 ignored** (baseline 669 on current PreRelese + 2 new tests). `cargo build` clean, exit 0. Branch `ranger-toolcall` pushed to origin; no PR opened (Cobble jr opens it).

### Fixed (task 333 — backend label in web chat + Gemini additionalProperties strip)

- **Web chat now says WHO answered** (task 333, John's ask 2026-11-14): every chat reply carries an explicit `backend` tag — `server`, `desktop`, or `gemini` — rendered as the sender label on the response bubble (e.g. `server: ...`), per turn, so it follows the backend even when it switches mid-conversation. The bus `from` (`ollama_server` / `ollama_desktop` / `gemini`) was already normalized by the main.rs CPU forwarder and forwarded by the bridge, but the label was only implied by `from`; now `bridge_out_message` (`src/io/web_server/mod.rs`) stamps an explicit `"backend"` field on every `llm_output` / `ollama_response` WebSocket message via `backend_display_name` (unknown senders such as `cpu` read as `helix`, never `cpu`), and `appendChat` (`src/io/web_server/static/index.html`, embedded via `include_str!`) renders `msg.backend` (falling back to `msg.from`) through a `backendLabel()` normalizer that also strips a stray `ollama_` prefix. New test `bridge_tags_llm_output_with_backend` drives the bridge with all five `from` shapes and asserts the tag. The old `Cpu::handle_llm_response` path (which would have stamped `from: "cpu"`) is dead code — `handle_bus_message` has no callers — so the forwarder is the only live path.
- **Gemini no longer 400s on MCP schemas** (task 333): `sanitize_gemini_schema` (`src/io/llm_gemini/mod.rs`) now strips `additionalProperties` alongside `$schema` / `$id`. MCP servers (schemars) emit `"additionalProperties": false` on every object schema and Gemini's API rejects it (`Unknown name "additionalProperties" at 'tools[0].function_declarations[31].parameters'` — John's live error named declarations [31],[32],[33],[38],[39],[40],[41],[42], the MCP tool declarations). The sanitizer already recurses into `properties` / `items` / `anyOf` / `oneOf` / `allOf` / `prefixItems`, so the one-line remove covers nested schemas too — this fixes the 400 for ALL MCP servers at once (wire, google, chat) and makes the mcp_wire PR #1 schema fix redundant for Gemini (still worth merging for correctness). New test `gemini_declarations_strip_additional_properties` asserts the field is gone at top, nested, deeply nested, and array-item levels while the rest of the schema is intact.
- **Ollama timeout 90s → 300s: already done, no change** (task 333.1): `REQUEST_TIMEOUT_SECS` in `src/io/ollama/mod.rs` is already 300 — PR #49 (commit 10450b6) raised it alongside the chat timeout. The 90s reading came from the stale dirty main checkout at 8f440e0, which predates 10450b6. The existing test `test_request_timeout_covers_cold_load` already asserts `>= 300`.
- **Tests**: `cargo test --lib` **669 passed / 0 failed / 4 ignored** (baseline 667 on current PreRelese — 660 + 2 from PR #52 + 5 from PR #53 — plus the 2 new tests). `cargo build` clean, exit 0. `cargo test --doc` **1 passed / 0 failed / 1 ignored** (the task-329 doctest, fixed on PreRelese by PR #51 — full suite green). `cargo check --lib` zero warnings. Frontend JS validated with `node --check` on the extracted script. Branch `ranger-backend-label` pushed to origin; no PR opened (Cobble jr opens it).

### Fixed (tasks 330 + 331 + 332 — Gemini key leak, self-improve .git guard, wire read-tool allowlist)

- **Gemini API key no longer in the URL** (task 330, C1 — triple-review Critical): the Gemini client sent the API key as a `?key=` URL query parameter (`src/io/llm_gemini/mod.rs:100`, `:545`, `:575`), so the key landed in URLs — visible in logs, proxies, and error reports. The key now goes in the `x-goog-api-key` HTTP header instead: `call_gemini` and `call_gemini_tools` take an `api_key: &str` parameter and set `.header("x-goog-api-key", api_key)` on the request; all three URL construction sites build a bare `...:generateContent` URL with no query string. The mock test (`gemini_tool_loop_emits_spawn_subagent_call`) now proves both halves — the mock matches the `x-goog-api-key` header and requires the query string to be absent (`Matcher::Missing`). Grep confirms zero `?key=` usages remain in the Gemini client. The log redactor already masks `api-key` fragments. Caveat: live Gemini verification needs the R630 (sandbox has no live key) — the header form is the documented Gemini auth method, but no live call was made here.
- **Self-improve diffs can no longer touch `.git`** (task 331, C2 — triple-review Critical, must land before Phase 2): `resolve_diff_path` (`src/self_improve/evaluator.rs:232`) validated relative/no-`..`/non-absolute paths but did not exclude the worktree's `.git` directory, so a diff could overwrite the repository itself (now live, not latent, since PR #45 wired the evaluation arm). Any path with a `.git` segment (root `.git/config`, bare `.git`, or nested `sub/.git/...`) is now rejected with `rejected diff path inside .git`; `.gitignore` is a normal file and still allowed. New unit test `diff_path_inside_git_is_rejected` asserts the rejections and the `.gitignore`/normal-path allowances.
- **Wire MCP server added to the chat-command read-tool allowlist** (task 332): `read_tools_for` (`src/chat_command/mcp_handler.rs`) was hardcoded for `google` and `chat` only, so every wire call via the `!` envelope was rejected as "not a read tool" (seen live 2026-11-14). Added a `wire` arm: `["interfaces", "analyze_pcap", "capture"]` — all three wire tools are read-only. New test `read_allowlist_wire_reads_only` asserts the three tools plus the fail-closed cases (unknown tool on wire, unknown server).
- **Tests**: `cargo check --lib` exit 0, zero warnings. `cargo test --lib` **662 passed / 0 failed / 4 ignored** (baseline 660/0/4, +2 new tests). Bin (main) 647/0/4, installer 14/0, all integration targets green (evals 10, harness 12, okf 3, planner 3, reflection 1+2, runtime 1+1, ssh 1, unix_socket 1). JS voice-tuning 9/9, voice-wav 9/9. `cargo build` clean. Full `cargo test` exit is 101 on the ONE pre-existing task-329 doctest (`preload_model` in `src/io/ollama/keepalive.rs`, E0728/E0425) — untouched by this branch, separate task. One flaky lib test (`test_read_preload_flag_false_uppercase`, env-var race in parallel tests) failed on the first full run and passed on retry and in isolation — pre-existing, unrelated. Branch `ranger-330-332` pushed to origin; merged as PR #52.
### Fixed (task 329 — keepalive doctest; full `cargo test` green)

- **Failing doctest fixed** (`src/io/ollama/keepalive.rs`, task 329, doc-comment-only): the `preload_model` # Example did not compile — it called `preload_model(...).await` inside a non-async `fn main` with the function out of scope (E0728 + E0425), the sole failure in full `cargo test` (lib 660/0/4, all integration targets green). The example now wraps in `#[tokio::main] async fn main()` with `use helix::io::ollama::keepalive::preload_model;`, keeping the ```no_run fence (no ```ignore downgrade — per Surveyor 1's repair plan, verified in a scratch crate first). Root cause: the example predated the wiring; keepalive.rs was an orphan file until PR #49 declared `pub mod keepalive`, which made this doctest reachable for the first time.
- **Tests**: `cargo test --doc` keepalive 1 passed / 0 failed; full `cargo test` **exit 0** — lib **660/0/4**, bin **645/0/4**, all integration targets ok, doctests **1 passed / 0 failed / 1 ignored**; `cargo build` exit 0. Only warnings are the 2 pre-existing task-273 `unix_socket_test` unused-import warnings. Branch `ranger-329-keepalive-doctest` pushed to origin; no merge to PreRelese — John's tap after this report.

### Fixed (tasks 325 + 326 + 327 — Helix harness: per-cycle evaluation arm, restart signal, Windows test compilation)

- **Per-cycle evaluation arm wired** (task 325, H1 — the single highest-leverage harness fix): `evaluate_proposal` (src/self_improve/evaluator.rs:307) was never called from production code, so intaked proposals sat forever. New `evaluate_oldest_proposal` picks the oldest stored proposal with status "proposed" and evaluates it via `evaluate_proposal` with the caller's runner, and `routine_self_improve` (src/cpu/mod.rs) now calls it after intake, bounded by the cycle deadline, recording the outcome in the ledger's `proposal_outcomes` ("evaluated:<reason>" / "eval-skipped" / "eval-error:<e>"). Two gaps closed while wiring: (1) `RealRunner.work_dir` was never set — `evaluate_proposal` would have run cargo in the wrong directory (nothing constructs a `RealRunner` anywhere); added `set_work_dir` to the `TestRunner` trait, called right after `git.add_worktree`, implemented for `RealRunner` and `FakeRunner` (which records it for assertion). (2) `ProposalRecord` carried no diff files, so the arm could never evaluate anything — added `diff_files: Vec<DiffFile>` (`#[serde(default)]`, old records parse) to the record; the arm skips records with no diff files (logged, not an error) since the worker returns prose only. The repo is the runtime dir (the checkout in the standard deployment); the arm skips when it is not a git checkout. The D5 gate (task-242 eval set) is now APPROVED, so promotion unblocks once this wiring lands — but `[self_improve] eval_set_approved` still needs to be set true in the live R630 config (John's config change, not this task).
- **Restart signal fixed** (task 326, H2): `count_restarts` (src/self_improve/metrics.rs:223) scans `<rt>/logs/` for the boot marker, but main.rs:139 only `println!`d it to stdout, so it always returned 0 in production and the loop's "restarts detected" trigger never fired. main.rs now appends one "Helix is running..." line per startup to `<rt>/logs/boot_marker` (after the runtime dir is resolved, creating the logs dir first), so the marker is in a file the scanner reads. Also fixed the trigger to use NEW restarts only: `count_restarts` is cumulative, so the cycle now diffs it against the previous ledger entry's `restart_count` (`latest_entry`) and fires only on a positive delta — otherwise the signal would fire every cycle after the first restart. The raw count is still recorded in the ledger; the signal (and the dispatch decision) uses the delta. One existing test (`self_improve_stop_file_mid_cycle_aborts_next_and_reenable_resumes`) relied on the old every-cycle firing and was updated to simulate a second restart before cycle 3 (its purpose — stop-file abort/resume — is unchanged).
- **Windows test compilation** (task 327, Claude HC1 / Grok P0): the `stub_ssh` test helper (src/chat_command/mod.rs) uses `std::os::unix::fs::PermissionsExt` and a `#!/bin/sh` script, so it cannot compile on Windows. Gated `stub_ssh` and its four callers (`tick_asus_reply_carries_exit_status`, `tick_asus_routes_to_stub_ssh_with_expected_argv`, `tick_asus_rejections_make_zero_ssh_calls`, `tick_asus_disabled_makes_zero_ssh_calls`) with `#[cfg(unix)]`. Production code was already properly gated (`executor.rs` `#[cfg(unix)]` blocks with `#[cfg(not(unix))]` fallbacks; `src/io/unix_socket.rs` is `#[cfg(unix)]` in `src/io/mod.rs`), so the test helper was the only Windows blocker. Caveat: the sandbox cannot compile for Windows — the ASUS build is the real verification.
- **Tests**: `cargo check --lib` exit 0, **zero warnings**. `cargo test --lib` **643 passed / 0 failed / 4 ignored** (baseline 639/0/4, +4 new tests: 3 evaluation-arm tests — evaluates a record with a diff + runner work-dir assertion, skips a diff-less record, returns None when empty — and 1 restart-signal test `count_restarts_sees_boot_marker_file`). `cargo check --tests` is baseline-identical (only the known task-262 installer `include_str!` errors and 2 pre-existing task-273 `unix_socket_test` warnings). JS voice-tuning not touched. Branch `ranger-harness-325-327` pushed to origin; no merge to PreRelese — John's tap after this report.

### Fixed (tasks 320 + 321 — task-list repair + web auth dedupe; PreRelese red → green)

- **Task-list conflict resolved** (`.zed/task_list.json`, task 320): merge 2d2557d had committed one unresolved conflict block (lines 3797–3933), so the file was not valid JSON. Resolved by line-splice (no `json.dump` rewrite): the PR-line 313/317/318/319 stay done with results; John's decomposition tasks are re-filed as **322** (web_server, in_progress, 322.1 done — `auth.rs` already exists) and **323** (cpu, pending), with corrected line counts (mod.rs 4,074 / cpu mod.rs 2,819, not "158k"/"124k"). Tasks 320/321 carried in from the local filing. File now parses, **138 tasks**, no markers.
- **Auth dedupe — the build break is fixed** (`src/io/web_server/auth.rs`, `src/io/web_server/mod.rs`, task 321, full dedupe option b): the auth split had left mod.rs's six private auth helpers calling `ct_eq` with no import in scope (`E0599` at mod.rs:506), while `auth.rs` held unused pub copies. `auth.rs` is now the single canonical home for all six helpers + `OkfWriteAuth` + `REDACTED`, with mod.rs's richer behavior preserved — `http_token_ok` accepts lowercase `bearer `, `require_okf_write_token` keeps the **dual-token** acceptance (web token OR grok-cli's OKF `auth_token`; a single-token check would have broken grok-cli OKF writes), `require_web_token` keeps its `(StatusCode, &'static str)` error body, and redaction keeps `***REDACTED***` with the wide fragment list and formatting preservation. mod.rs's duplicates are deleted (126 lines) and callers route via `use auth::{...}`. The two warnings are fixed as part of the rewrite (auth.rs's unused `v` and the redundant test-module `HeaderMap` import; mod.rs's test-only `http_token_ok`/`HeaderMap` moved into the test module).
- **Tests**: `cargo check --lib` exit 0, **zero warnings** (was 1 error + 1 warning at the tip). `cargo test --lib` **639 passed / 0 failed / 4 ignored** — new baseline (638 at the tip + 1 new lowercase-bearer test; the mod.rs auth tests were kept for coverage, so the count is above Surveyor's 628/630 estimate). `cargo check --tests` is baseline-identical (only the known task-262 installer `include_str!` errors and 2 pre-existing task-273 `unix_socket_test` warnings). JS voice-tuning 9/9. Branch `ranger-320-321-repair` pushed to origin; no merge to PreRelese — John's tap after this report.

### Changed (task 317 — all Cargo.toml dependencies updated to latest)

- **37 direct dependencies updated to latest** (crates.io, 2026-11-07; `Cargo.lock` regenerated): log 0.4.35, libc 0.2.191, tokio 1.54.1, axum-server 0.9.0, hyper 1.12.0, hyper-util 0.1.21, tokio-rustls 0.26.6, rustls 0.23.46, rustls-pemfile 2.2.0, tower 0.5.3, futures-util 0.3.34, tokio-util 0.7.20, agent-client-protocol 5.0.0, serde 1.0.229, serde_json 1.0.154, toml 1.2.1, tracing 0.1.44, tracing-subscriber 0.3.23, chrono 0.4.45, chrono-tz 0.10.4, anyhow 1.0.104, async-trait 0.1.92, rand 0.10.3, uuid 1.29.1, regex 1.13.1, notify 8.2.1, native-tls 0.2.18, pulldown-cmark 0.13.6, similar 3.2.1, sha2 0.11.1, rmcp 3.9.0, ssh2 0.9.7, russh 0.65.1, rand_core 0.10.1, getrandom 0.4.3, mockito 1.7.2, tokio-tungstenite 0.30.0. **Major bumps that required code changes**: agent-client-protocol 2.2.0 → 5.0.0 (ACP restructured: `schema::v1` → `v1::schema`, `Agent::builder()` → `Agent::v1()`, `Responder`/`ConnectionTo`/`Dispatch` → the V1-marked versions, `util::internal_error` (now private) → `Error::into_internal_error` / `Error::new(INTERNAL_ERROR, msg)`; `src/acp/server.rs`, `src/acp/protocol.rs`) and russh 0.63 → 0.65.1 (`Handler::auth_publickey_offered` now takes `PublicKeyOffer`, `auth_publickey` now takes `VerifiedPublicKey`; `src/ssh/handler.rs`). notify 6 → 8.2.1, getrandom 0.3 → 0.4.3, and axum-server 0.8.0 → 0.9.0 needed no code changes. **Kept**: imap 3.0.0-alpha.15 (latest stable 2.4.1 is older); prereleases skipped (libc 1.0.0-alpha.5, rustls 0.24.0-dev.2, notify 9.0.0-rc.7).
- **Tests**: `cargo test --lib` 606 passed / 0 failed / 4 ignored (baseline 606/0/4, unchanged); `cargo check --bin helix` clean. `cargo check --workspace` still shows only the pre-existing task-262 installer `include_str!` errors (fresh-checkout `config.toml` / `.grok` manifest absent) — unrelated to this update. Branch `ranger-317-deps` pushed to origin; no merge to PreRelese — John's tap after this report.

### Fixed (task 313 — WS auth gate for routine CRUD + slash_cmd)

- **All mutating WebSocket arms now require the web token** (`src/io/web_server/mod.rs`, task 313, folded in with the Nov 7 review's `slash_cmd` finding): the same `if !state.auth_token.is_empty() && !authed` gate as `config_save`/`manifest_save` now guards `routine_toggle`, `routine_create`, `routine_update`, `routine_delete`, and `slash_cmd`. The `slash_cmd` arm was the sharp one — its dispatcher includes `/support send` + `/support approve` (real SMTP; an unauthenticated client could approve then send in one session), `/support drafts` (customer email bodies), `/persona approve`, `/bayes reset`/`update`, `/set`, and `/log` — while the same actions over HTTP are all behind `require_web_token` middleware. Each rejected arm replies in its own shape so the UI surfaces it (`routine_status`/`routine_saved` with `ok:false` + `msg`; `slash_cmd` via the bus as an `ollama_response`, so it shows in chat). The `chat` arm was deliberately left ungated — gating it is a product decision John has not made. Fail-open when no token is configured is preserved everywhere.
- **Tests**: new `ws_mutating_arms_require_auth` drives the real `/ws` endpoint over a live socket (`tokio-tungstenite` 0.29 dev-dep — already in Cargo.lock via axum, so the lock gains one line) and enumerates all seven mutating arms: unauthenticated attempts are rejected with no state change (registry, config file, and manifest all verified unchanged); after `{"type":"auth"}` the routine arms and `slash_cmd` work. `config_save`/`manifest_save` are negative-only in the test (their positive paths write files; already gated before this change). Full lib suite 606 passed / 0 failed / 4 ignored (baseline 605/0/4, +1 new test); `cargo check --bin helix` zero warnings. `cargo check --tests` is baseline-identical (only the known task-262 installer `include_str!` errors and 2× task-273 `unix_socket_test` warnings). Branch `ranger-313-ws-auth` pushed to origin; no merge to PreRelese — John's tap after this report.

### Added (tasks 302 + 311 — chat-command loop + task-handoff docs; task 263 flaky-test fix)

- **Chat-command loop + task-handoff docs** (`docs/chat-command-loop.md`, tasks 302.1 + 311.1): one doc covering both phases, written against the implementation (not the spec alone) — the `chat-command-watch` routine (every 1m, ships disabled), fail-closed `[chat_command]` defaults, sender gate first (only `cobble-jr`/`john`; `helix` excluded), trigger + no-shell executor with the hardcoded allowlist and metachar screen, `systemctl` read-only subcommands, timeout + output cap, the `[exit N]` reply format (task 308), chunking (`[n/m]`, 7500 B), tick budget + per-tick cap, the ASUS relay (Phase 2, starter PowerShell allowlist, finalize at drill), the task-handoff envelope schema + both JSON examples, parse-or-fallback dispatch, the async LLM path (ACK, per-backend FIFO queue, scope-enforced tool allowlists, reports citing the task hub id), the scope vocabulary (both orders accepted for known domains `notes`/`gmail`; Gmail write names best-effort), the known v1 limits (in-memory queue, write reports do not enumerate writes, timeout reports carry no partials, no hostname tool in the read role), the audit log (`$HOME/.helix/logs/error_log.md`) + troubleshooting table, and the live drill status (Phase 1 drill open; 311 drills: (a)(b)(d)(f) PASS, (c)/(f1) FAIL on the .149 Ollama backend, (e) NOT RUN). NOT done (left pending per scope): 302.2 + 311.2 (live drills, John's steps / drill-runner).
- **Flaky chat_history test fixed** (`src/chat_history.rs`, task 263, test-only — no production code changed): `clear_empties_history` was the only chat_history test outside `with_clean_history`, so it ran without `test_env_lock` and mutated the shared process-global history (and appended to the real `logs/chat_history.jsonl` when the env var was unset) while other chat_history tests ran in parallel. Its body is now wrapped in `with_clean_history`. Repro (263.1) fired repeatedly on unfixed code: `corrupt_lines_dont_break_reload` panicked at `src/chat_history.rs:324:13` (2/8 runs, plus 4 clear failures in 6 earlier runs). Audit (263.3): no other default-suite test touches the shared globals without the lock (`test_handle_gemini_no_key` returns early before `record_turn`; `test_handle_ollama_live` is `#[ignore]`d; no test sets `HELIX_CHAT_HISTORY_FILE` outside `chat_history.rs`); the stray `logs/chat_history.jsonl` (all `x`/`y` turns) was test pollution and was removed. Verify (263.4): chat_history 10x 0 failures, full lib 10x 0 failures (605/0/4), single-threaded full lib 605/0/4.
- **Task-list audit flips (bot review 2026-11-05)**: tasks 169, 171, 212, 213, 222, 234, 247, 254, 268 marked done with review evidence in each `results` field (171 carries the caveat of no separately recorded live run from the R630; 213 records the hermetic-seams mechanism, not `HELIX_MCP_CONFIG_PATH`; 247 is subsumed by 237's OnceLock cache; 268 records the deliberate Citrinet-for-whisper substitution); 224 closed as a duplicate of 273 (same 2 unix_socket_test warnings; 273 kept, Quartermaster-tracked). New tasks filed from the review's Part B must-fixes: 313 (WS routine CRUD bypasses the web-token gate, high), 314 (log cleanup dead code, high), 315 (Cpu mutex starves heartbeat, high), 316 (hot-path file I/O, high); plus 317 (update Cargo.toml dependencies to latest, medium, from John's 2026-11-05 RustRecon scan).
- **Tests**: lib suite 605 passed / 0 failed / 4 ignored (unchanged count — the 263 fix adds no new tests, it un-flakes an existing one); `cargo check --bin helix` zero warnings; `cargo check --tests` baseline-identical (only the known task-262 installer errors and 2× task-273 warnings). Branch `ranger-311-302-263` pushed to origin; no merge to PreRelese — John's tap after this report.

### Fixed (tasks 308 + 312 — chat-command [exit N] + error-log review chatter)

- **Chat-command replies now carry the exit status** (`src/chat_command/mod.rs::format_reply`, task 308): the exit line moved from before the output (where only non-zero codes rendered, and exit 0 was silently omitted) to AFTER the output, before chunking, so it rides the last chunk — `Some(N)` renders as `[exit N]` (including `[exit 0]`), `None` (killed by a signal) renders as `[exit signal]` (replacing the old `[exit: killed by signal N]`). Timeouts keep their `[TIMEOUT ...]` line up top and get no second outcome note. Both the local and ASUS paths share `run_and_reply` → `format_reply`, so one change covers both; the allowlist, sender gate, and chunk size are untouched.
- **The nightly error-log review no longer counts its own chatter as errors** (`src/cpu/mod.rs::is_counted_error_line`, task 312): three prefix exclusions, applied after the timestamp/window checks and before the marker match (same position as the task-293 exclusions), so genuine errors still count — `CPU routine_run:` lines (the routine NAME can contain a marker word, so "Error log review" counted itself and re-armed the fixer every night; the Nov 5 report armed on exactly 2 such lines), `CPU received unknown routine_run:` (same dispatch chatter), and `chat-command:` lines (audit records of the chat loop's own operation — rejections, spawn failures, execution records, task events; the echoed command/reason/task text can contain marker words, e.g. a `grep Error ...` command or a `spawn failed` note). The exclusion is by line prefix, not substring: a genuine `ERROR:` line that merely mentions a routine still counts. The arming window, attempt budget, and shell behavior are untouched — only the counting predicate changed. `findings.recent` is built from counted lines only, so the exclusions also keep chatter out of `maybe_nightly_fix` input, as with 293.
- **Tests**: 9 new tests (308: `format_reply` exit 0 / exit 1 / signal / last-chunk-only / real hostname + grep-no-match / real SIGTERM self-kill, plus tick-level local + ASUS replies carrying `[exit 0]`; 312: 9 new predicate assertions incl. the exact Nov 5 misfire line, plus a routine-only fixture test — 10 chatter lines → 0 counted, `recent` empty, and `fix_autonomy_decision` stays `ProposeOnly` so the loop does not arm). Full lib suite 605 passed / 0 failed / 4 ignored (baseline 596/0/4 + 9, zero regressions), single-threaded and parallel; `cargo check --lib` and `cargo check --bin helix` both zero warnings; `cargo check --tests` baseline-identical (only the known task-262 installer errors and 2× task-273 warnings). NOT done (left pending per scope): 308.2 (live re-drill: `!uptime` shows `[exit 0]`, John's step after deploy) and 312.2 (confirm the next nightly report shows the review disarmed, or armed only on genuine errors). No push, no PR — parent's tap after this report.

### Added (tasks 309-310 — chat-command task handoff, Phase 3)

- **Task-handoff envelope parser + dispatch** (`src/chat_command/envelope.rs`, task 309): a `!` rest that parses as JSON with a valid `how` dispatches structured — `how: command` goes to the existing no-shell executor with `time` overriding `command_timeout_secs` when present (routing by `which: local/asus`, not by an `asus:` prefix inside the JSON command), `how: llm` goes to the task handler. Parse-or-fallback keeps hand-typed `!uptime` working: non-JSON, or JSON without a valid `how`, falls back to the plain command path. Malformed structured messages (missing task/command, unknown backend, missing/malformed/unknown scope, oversize over 8 KB, bad time) post a rejection reply naming the problem and execute nothing. The sender gate still runs FIRST, before any parsing, and all replies/rejections reuse Phase 1 chunking (`[n/m]`, 7500 B) and audit logging. Scope note: the spec's §3 table says `read` / `write:<domain>` but its §3 LLM example says `gmail:read` — the parser accepts both orders for known domains (`notes`, `gmail`), normalizing to the table form for reports, so the spec's own example parses verbatim. Task 309's "stub" note is moot: 310 was built in the same branch, so `how: llm` wires to the real handler, not a stub.
- **Async LLM task handler** (`src/chat_command/task_handler.rs`, task 310): takes (task string, backend, time budget, scope) and spawns via Helix's EXISTING agent-run machinery (`tools::subagent_tool::dispatch_spawn` — the commander path; no new LLM client). The accepting tick posts an ACK (`task #<id> accepted, running on <backend>, budget <time>s`) and returns; the detached runner posts the RESULT / failure / timeout report (citing the task hub id, chunked, never starting with `!`) when the run finishes, then advances the queue. One running task per backend; a task for a busy backend QUEUES FIFO per backend with a reply stating the backend is busy, the queue position, and the running task id; a task for an idle backend runs immediately; no queue cap in v1. Backend mapping reuses the existing task-217.1 spawn mapping (`server` → `lan_ollama`, `desktop` → `local_ollama`, `gemini` → `gemini`).
- **Scope enforcement by tool allowlist** (task 310): a scope maps to a managed persona role file (`<runtime_dir>/agents/chat-task-read.md`, `chat-task-write-<domain>.md`) whose frontmatter `tools:` list is the allowlist passed as `role_hint` to the spawn. Read tasks get only read tools (static reads + Gmail reads); write tasks add only their domain's write tools. Persona files alone are NOT fail-closed (a missing file yields the full toolset), so the runner verifies the filtered set before spawning — non-empty, a subset of the scope allowlist, and containing a write tool for write scopes — and refuses with a report on any failure. Read reports state explicitly that no writes were made (the write tools were absent, so the agent could not have written). Known v1 limits (documented in code, not hidden): Gmail write tool names are best-effort (not confirmed against the live google-mcp tool list — a `write:gmail` spawn with no advertised Gmail write tool is refused, never run read-only); queue + running state are in-memory (a restart drops queued/running tasks without a report); write reports state the domain limit but do not enumerate the writes (no tool-call trace in the spawn report); timeout reports carry no partial results (the spawn timeout cancels the run). The 309/310 unit + tick tests cover the spec §9 parser/handler cases; the live drills are task 311 (John's steps, after deploy).
- **Tests**: 25 new tests (envelope parse/validation/fallback/rejection/oversize incl. the spec §3 example verbatim; scope allowlist + fail-closed verification incl. the missing-file full-toolset case; role-file write/skip/rewrite; per-backend FIFO queue + stale-completion guard; report header classification + never-`!`; tick end-to-end: JSON command, JSON ASUS-not-enabled, JSON LLM ACK + role file under the runtime dir, busy-backend queue with position, malformed/unknown-backend rejections + helix structured ignored, invalid-`how` fallback to the plain path, oversize rejection). Full lib suite 596 passed / 0 failed / 4 ignored (baseline 571/0/4 + 25, zero regressions); `cargo check --lib` and `cargo check --bin helix` both zero warnings. NOT done (left pending per scope): task 308 (`[exit N]`) and task 311 (docs + live drills). No push, no PR — parent's tap after this report.

### Added (tasks 296–301, 305–306 — chat-command loop, Phase 1 + Phase 2 code)

- **Helix watches a dedicated chat-hub room and runs read-only diagnostics posted there** (`src/chat_command/`): a `chat-command-watch` routine (every 1m, seeded `enabled: false` — John enables after reviewing `[chat_command]`) polls via chat-mcp, executes commands from authorized senders only, and posts output back to the same room, chunked to the hub's 8 KB cap. No LLM is spawned on the tick path (in-process only, like `support-mail-watch`).
- **Fail-closed by construction**: `allowed_senders` defaults to EMPTY (nothing executes until configured); the sender gate runs FIRST, before any parsing — only `cobble-jr` and `john` execute, and `helix` itself is excluded (loop prevention: Helix's replies can never re-trigger); the cursor (`<runtime_dir>/chat_command/state.json`) persists per message and a corrupt/missing state seeds to the room's latest id (never replays old commands); a tick budget (~45 s) plus an in-progress guard keeps ticks from overlapping.
- **No shell, ever, on the command path** (`src/chat_command/executor.rs`): whitespace-split argv, metachar rejection (`| > < ; & $ \` " ' * ? ~ ( ) { }`, control chars), a hardcoded allowlist in code (NOT config: `cat, tail, head, grep, ls, ps, df, free, uptime, whoami, hostname, systemctl` with `systemctl` restricted to `status/is-active/show/list-units`), direct `std::process::Command` spawn with timeout, output cap, and audit logging via `log_to_file`. `run_shell` is deliberately not used here (it allows writes).
- **Phase 2 ASUS relay** (`src/chat_command/asus.rs`): `!asus: <command>` routes over Tailscale SSH (`ssh -o BatchMode=yes -o ConnectTimeout=15 -i <key> <user>@<host> <words...>`) with the same sender gate and metachar screen applied BEFORE ssh, replies labeled `asus$ <command>`, and fail-closed behavior (disabled/unconfigured → not-enabled reply, zero ssh attempts). ASUS allowlist is the PowerShell starter set (`hostname, whoami, Get-Process, Get-Service, Get-ComputerInfo, systeminfo`, matched case-insensitively) — to be finalized against the confirmed ASUS shell at drill time (task 306's documented assumption).
- **Bin-target fix (same PR #32 pattern)**: `src/main.rs` declares its own module tree, so it needed `mod chat_command;` alongside the lib's `pub mod chat_command;` — without it `cargo check --bin helix` failed with E0433 while lib tests stayed green.
- **Tests**: 42 new tests (config fail-closed defaults, state round-trip/corrupt/missing, executor parse/allowlist/timeout/cap, chunking byte-boundary + multibyte reassembly, tick end-to-end with stub `mcp__chat__*` tools: authorized/unauthorized/non-`!`/empty/asus-not-enabled/corrupt-reset/cap/guard/chunking, ASUS stub-ssh argv + zero-ssh rejection/disabled cases, registry seed + merge tests, CPU dispatch quiet-skip test). Two test-only fixes during the run (control-char test used whitespace separators; chunk test misjudged reply length) and one pre-existing test updated (`seed_creates_hartbeat_jobs` now also excludes the intentionally-disabled `chat-command-watch`, like `mail_check`/`self-improve`).
- **Verified**: `cargo test --lib` 557 passed / 0 failed / 4 ignored (baseline 515/0/4 + 42 new, zero regressions); `cargo check --lib` zero warnings; `cargo check --bin helix` zero warnings. NOT done (left pending per scope): tasks 302/307 (docs + live drills) and tasks 303/304 (John's ASUS verify/setup steps). No push, no PR — John's tap after this report.

### Fixed (task 294 — parallel-run race in tool_definitions cache-count tests)

- **Double-build on a shared cache miss — a genuine production bug, not just a test artifact** (`src/tools/mod.rs::tool_definitions`): the slow path read the cache, dropped the lock, built, then re-took the lock to store — so two threads that both missed the cache built concurrently, and both executed the test-only `BUILD_COUNT` increment. The Nov 1 Quartermaster run caught it as a different cache-count test failing each parallel run (`invalidation_triggers_rebuild` asserting 2 vs 1, then `tool_definitions_excluding_uses_cache` the other run) while single-threaded stayed green. Production impact today was wasted work (and a double MCP bridge fetch when MCP is enabled); content stayed correct via last-writer-wins on identical input. Fix: the slow path now holds the definitions-cache write lock across check → build → store (single-flight), counting only the stored build; a thread that waited finds the fresh cache and returns it without rebuilding. Poisoned-lock recovery via `into_inner` (same pattern as `test_env_lock`). Deadlock audit: `build_tool_definitions()` never takes this lock and never calls back into `tool_definitions()` (OKF access is `try_lock`, MCP access takes only the manager lock, which no holder waits on this lock to release).
- **Deterministic repro kept as the regression test** (`concurrent_cache_miss_builds_once`): under `test_env_lock`, invalidates, resets `BUILD_COUNT`, and fires 8 threads at the cold cache behind a barrier. Failed 3/3 pre-fix with count 8 vs 1; passes 5/5 post-fix.
- **Locked the unlocked test callers** (test-only): `mod.rs` — `test_tool_definitions_stable_across_calls`, `test_tool_definitions_is_array`, `test_scan_projects_tool_is_registered_in_definitions`, `test_tool_definitions_includes_project_scanner_tools`; `subagent_tool.rs` — `schema_registered_and_execute_dispatched`; `persona.rs` — all five toolset tests (`unknown_tool_names_warned_and_ignored`, `empty_after_filter_falls_back_to_full_set`, `spawn_subagent_never_allowlisted`, `no_file_means_unfiltered_toolset`, `searcher_allowlist_hides_file_writing_tools` — the last two sit past the first audit window and were caught by the re-audit script). Re-audit result: zero unlocked `tool_definitions`-path callers in the three test modules. Deliberately not locked: `empty_task_is_rejected` (parse fails before any env/cache touch), `nested_spawn_is_refused_at_depth_limit` (depth guard fires first), `commander_prompt`/`parse_backend`/`gemini_sits_last` (pure/static, no cache or env reach); `compose_subagent_prompt` builds prompt text only and never touches the cache.
- **Adjacent env race found by the 294.1 loop, fixed in the same discipline (documented extension):** the 5× pre-fix parallel loop reproduced `unknown_backend_is_rejected` failing 2/5 — `spawn_subagent` checks `HELIX_SUBAGENT_TEST_STUB` *before* backend validation, so a concurrent stub-setting test (all of which hold `test_env_lock`) made the test see stub output instead of "Unknown backend". Locked `unknown_backend_is_rejected` and `grok_backend_reports_not_implemented` (same path); the cache-count race itself did not reproduce in those 5 runs, which is expected for the flaky window — the deterministic repro above proves it instead.
- **Verified:** `cargo test --lib` 3× parallel green at 515 passed / 0 failed / 4 ignored (baseline 514/0/4 + 1 new test); single-threaded 515/0/4; `cargo test --lib tools::` 3× green at 83/0/0; `cargo check --lib` zero warnings; `cargo check --bin helix` zero warnings; `cargo check --tests` baseline-identical (only the known task-262 installer `config.toml` error and the 2× task-273 unix-socket warnings, nothing new). No push, no PR — John's tap after this report.

### Fixed (task 293 — error-log review false positives)

- **Nightly review counted agent terminations, metrics lines, and fixer reports as errors** (`src/cpu/mod.rs::is_counted_error_line`): the Oct 30 R630 breakdown was 5650 `[AgentState] HALTED` lines, 2979 `self_improve: metrics` lines, and 1119 `nightly fix attempt` lines out of 9749 marker-matching lines, and the fixer then chased those false findings and logged thousands more HALTED lines (6099 in hour 06 on Oct 30), so alerts grew night over night (5366 → 7021). Three prefix exclusions, applied after the timestamp/window checks and before the marker match, so genuine `ERROR:`/`Failed` lines still count: `self_improve: metrics` lines are telemetry (the `routine_failed` counter trips the `failed` substring even at `routine_failed=0`); `nightly fix attempt:` lines quote old errors and must not be re-counted as new ones; bare `[AgentState] HALTED:` terminations (`Terminal step reached`, `test termination`) are not failures — `halt()` fires on normal completion too (runtime_loop.rs halts on FinalAnswer and on planner Error alike). Any other HALTED reason still counts (`watchdog tripped`, `Tool failed: ...`), mirroring the acp/agent.rs rule that only `Tool failed:` is a genuine halt error.
- **Fixer input (293.3):** no separate fixer change was needed — `findings.recent` is built from counted lines only, so the exclusions above automatically keep terminations, telemetry, and fixer quotes out of `maybe_nightly_fix` input. Volume investigation: all three `RuntimeLoop` construction sites are single-run-per-call (ACP turns, `run_unified_agent`, one `tokio::spawn` agent path), the loop itself is bounded by `max_steps` plus the task-210 consecutive-call check, and the burst was time-boxed to one hour before stopping — no runaway proven, so no new bound was added. If the burst recurs it is now log volume only (rotation-capped): it can no longer fire alerts or arm the fixer.
- **Rotation (293.4):** no code change. `rotate_error_log_if_needed` is correct on inspection and covered by the existing cap test; the Oct 31 reading of 101,005 lines is the documented worst case (cap plus one day's regrowth between nightly reviews), not a missed rotation. Live check for John after deploy: confirm a `.prev` archive exists and/or the report shows a `(rotated ...)` line.
- **Tests:** new fixture test `error_log_check_excludes_293_false_positives` (9-line fixture: 2 benign HALTED, 2 metrics, 1 fix-attempt quote, 4 genuine lines → total 4, recent holds only the genuine lines) plus 7 new predicate assertions; the task-276 expectations are preserved (`watchdog tripped` still counts, chatter still 0).
- **Verified:** targeted error-log tests 8/8 green; full lib suite 514 passed, 0 failed, 4 ignored (baseline 513/0/4 + 1 new test); `cargo check --lib` zero warnings (verified on the edited crate directly); `cargo check --bin helix` clean. No deploy, no merge: John merges and deploys, then runs the clear-endpoint live drill (still open from task 276) and confirms the next nightly review is quiet or shows only genuine errors.

### Fixed (Helix self-improving loop — PR #32 bin-target follow-up)

- **Bin target never compiled (PR #32 follow-up):** `src/main.rs` — the binary crate root, which declares its own module tree — was missing `mod self_improve;`, so `cargo build` failed with 27× E0433 "cannot find `self_improve` in the crate root" while `cargo test --lib` stayed green (the lib target declares it at `src/lib.rs:30`). Added the declaration after `mod voice;`, matching main.rs's plain-`mod` style. Verified: `cargo build --bin helix` finishes with zero errors, `cargo test --lib` 513/0/4 (baseline-identical), `cargo check --bin helix` clean. Note: `cargo check --bins` still fails on the installer bin's two pre-existing `include_str!` errors (missing root `config.toml` and `.grok/docs/system_manifest_root.md` — task 262, out of scope here and not a PR #32 item). Bin-target verification is now part of the bar so a lib-only green can never again mask a broken binary.

### Added (Helix self-improving loop — Ranger 1, tasks 277–291 in progress)

- **Task 277 — `[self_improve]` config section, fail-closed defaults** (`src/self_improve/config.rs`, `src/self_improve/mod.rs`): `SelfImproveConfig` loaded via the shared `config::load_section` helper, mirroring the `[voice]` precedent. Defaults: `enabled=false`, `phase=0` (collect-only), `cadence="daily 03:30"`, `max_proposals_per_week=3`, `max_open_per_signature=1`, `max_cycle_minutes=60`, `max_diff_lines=500`, `declined_cooldown_days=30`, `failed_eval_cooldown_days=7`, `max_worktrees=1`, `triage_backend="local"`, `draft_backend="gemini"`, `pr_opening=false` (D1 runtime OFF, queue-only), `eval_set_approved=false` (D5 gate CLOSED), `stop_file="SELF_IMPROVE_OFF"`, `worktree_dir="self_improve/worktrees"`, `ledger_path="self_improve/ledger.jsonl"`. A missing section, garbage input, or a wrong-typed value anywhere in the section falls the whole section back to these defaults with a logged warning (task 265 pattern: log keys, never values). Every key is documented as commented defaults in `example.config.toml`. Kill-switch check scaffolding (`check_kill_switches`, `routine_enabled_in_file`) landed in `mod.rs` with its unit tests; the handler wiring that calls it arrives in task 284.
- **Tests**: 5 config tests (missing section → all fail-closed defaults; partial section overrides only given keys; malformed value → whole-section fallback; garbage input → defaults; full-section fixture round-trip) + 5 kill-switch unit tests in `mod.rs` (each mechanism independently aborts; all-clear proceeds; routines.json read is byte-identical, no seeding).

- **Task 278 — metrics ledger** (`src/self_improve/metrics.rs`): `LedgerEntry` + `collect_cycle` (atomic temp + rename append, never rewrites history), `read_ledger` (corrupt lines skipped and counted, never fatal), `latest_entry`, counts-only `log_line` (`self_improve: metrics ...`), `count_restarts` (Helix startup marker in runtime logs), and the lenient `QmSummary` sidecar parser (`qm-summary.json` in the runtime dir; missing or unparseable = `qm_missing` gap flag, which blocks Phase 1 per spec acceptance — never a crash). Ledger lives at `rt/self_improve/ledger.jsonl` per `[self_improve] ledger_path`. Metadata-only by construction: counts, keys, totals — never log bodies, never `ErrorFindings.recent` lines, never secret-shaped values.
- **Tests**: 7 metrics tests (append/read round-trip; missing sidecar → gap, no crash; malformed sidecar → gap; partial sidecar parses leniently; chatter-only fixture = 0 errors with 322,685 total lines visible; no secret-shaped strings; log-line format).

- **Task 279 — read-only status view** (`src/self_improve/mod.rs::status_snapshot`, `src/io/web_server/mod.rs`): `GET /self_improve/status` on the PROTECTED router behind the existing `require_web_token` middleware — deliberately hardened versus the public `/support/status` (loop phase and kill states are operator-only). Returns phase, enabled, kill-switch states (config / stop-file / routine), budget limits + current open-proposal count, and the latest ledger entry (null before the first cycle). No mutating endpoints in this phase. Side effect: the two dead-code warnings from task 277 (`runtime_dir`, `live_config`) are resolved here — `status_snapshot` consumes both — so `cargo check --lib` is back to zero warnings.
- **Tests**: 1 route test (401 without token, 401 with wrong token, 200 with token + full snapshot shape against a staged config/routines/ledger).

- **Task 281 — routine + cycle handler, phase-gated** (`src/cron/registry.rs`, `src/cpu/mod.rs`, `src/self_improve/mod.rs::live_config_at`): `self-improve` routine seeded as `daily 03:30`, `enabled=false` — the existing `load_or_seed` merge carries it to deployments seeded by an older binary without touching John's choices. CPU arm `routine_self_improve`: kill switches FIRST (any one aborts before any work, naming the condition), collect from live sources (support snapshot, filtered error counts + per-file totals, restart-marker count, QM sidecar with gap flag — counts only, never `ErrorFindings.recent` lines), one ledger append + counts-only log line, phase-0 collect-only return, phase ≥ 1 with a failing signal (genuine recent errors or restarts) dispatches EXACTLY ONE worker via `dispatch_spawn` (`backend` = draft backend, `role_hint` = loop-worker, `timeout_secs` = cycle budget). A healthy cycle dispatches nobody. Never touches `maybe_nightly_fix` or its paths.
- **Tests**: 5 tests (registry: seeded-disabled + merge-pickup preserving John's disabled choice; CPU: phase-0 collects/proposes nothing, kill-tripped aborts before dispatch with an empty subagent registry, phase-1 on a restart signal dispatches exactly one loop-worker). `cargo check --lib` zero warnings.

- **Task 282 — worker brief, tight allowlist, proposal record** (`src/self_improve/worker.rs`, `agents/loop-worker.md`, `src/tools/subagent_tool.rs`): `LOOP_WORKER_TOOLS` (8 read-only tools; `spawn_subagent`/`run_shell`/`send_email` excluded by construction), `filter_loop_worker_tools` interposed in `run_subagent` for role `loop-worker` only — it FAILS CLOSED on zero match, a deliberate tightening versus the general persona mechanism's full-toolset fallback. The persona file ships in the repo and is seeded into the runtime persona dir before dispatch (never overwriting John's edits). `ProposalRecord` + `intake_proposal` in `rt/self_improve/proposals.json` (NOT the repo task list — a live-tree write avoided) with R3 trace validation (exact metric key from the latest ledger, exact known test name, or test-shaped name; free-text/missing/empty auto-rejected). The worker writes no files via tools — records and diffs are written handler-side.
- **Tests**: 7 worker tests (exact allowlist set, `spawn_subagent` never re-added, zero-match fails closed, metric- and test-traced intake accepted, message-content/missing/empty trace rejected, proposals round-trip, persona seed-once semantics) + worker-report parser test. Known limits documented in code: test-name existence is verified by the Phase 2 evaluator (intake cannot verify without running cargo); the Gemini draft path takes no tool definitions today, so on Gemini the binding constraint is brief + persona text while the filter still refuses zero-match spawns on any backend.

- **Task 283 — budget, cooldown, lesson engine** (`src/self_improve/budgets.rs`, `src/cpu/mod.rs`): `check_proposal_allowed` (rolling 3/week, 1-open-per-signature dedupe, declined 30-day cooldown, failed-eval 7-day cooldown per signature with changed-signature bypass), `CycleDeadline`, lesson/outcome recording via `memory_continuity` into durable memory. The handler now writes the ledger entry AFTER the worker completes so the cycle outcome (`proposal:<sig>` / `phase_failure:<reason>` / `cycle_timeout` / `parse_failed`) is recorded IN the entry; violations log as `phase_failure`, never a quiet skip; timeouts abandon with no partial proposal.
- **Tests**: 5 budget unit tests (4th-week blocked, 2nd-open blocked, declined 29d blocked/31d allowed, failed-eval 6d blocked/8d allowed + changed-signature bypass, deadline expiry). Cooldowns run from `ProposalRecord.updated_at` (status-change time, new field), not intake time. Lesson recording does NOT use `Cpu.state` (a different `AgentState` type — runtime counters, not the continuity type); it goes through a fresh unified state + `persist_memory_deltas` into `self.memory` (task-206 pattern). The 500-line cap is NOT enforced here — it is enforced hard in task 287, where a real diff exists.

- **Task 284 — kill switch, all three mechanisms** (`src/self_improve/mod.rs`, `src/cpu/mod.rs`, `src/main.rs`): `check_kill_switches` (config / stop-file / routine-disabled, in that order) + `kill_abort_message` (the line always names the condition), handler aborts before any work, `main.rs` sets the loop runtime dir (completing task 279's production wiring). A stop file appearing mid-cycle aborts the NEXT cycle (the in-flight cycle's handler-side intake stands; worktree abandonment is task 287's cleanup, since Phase 1 has no worktrees).
- **Tests**: 6 CPU handler tests (each mechanism independently aborts, mid-cycle stop aborts next with no proposal orphan, re-enable resumes) + 6 module tests (mechanisms, all-clear, abort-message naming, read-only routines flag).

- **Task 286 — narrow git wrapper** (`src/self_improve/git.rs`): `Command`-based, no git2. `validate_argv` runs before EVERY spawn (escape flags anywhere, subcommand allowlist, branch-name safety, `..` rejection); env sanitized per spawn (`GIT_ASKPASS`/`GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE`/`GIT_OBJECT_DIRECTORY`/`GIT_ALTERNATE_OBJECT_DIRECTORIES` removed, `credential.helper=` forced, local-only commit identity). Typed methods: `add_worktree`, `remove_worktree`, `create_branch`, `delete_branch`, `add_files`, `commit`.
- **Tests**: 4 fixture-repo tests (end-to-end add → commit → delete with the live branch untouched; 20-case rejection table with no side effects; path/cwd escapes; env sanitization). Documented minimal extensions to the spec's allowlist: `add` with strict in-worktree paths (without it new-file diffs could never be committed) and `worktree remove --force` (cleanup requires remove-then-delete ordering); branch ops run with cwd = repo (ref-only, never working-tree files) because after worktree removal no worktree cwd exists — commit/add stay pinned to the worktree, never the live checkout.

- **Task 287 — worktree evaluator, D5-gated** (`src/self_improve/evaluator.rs`): `evaluate_proposal` (pre-eval rejections for empty diff and >500 new-content lines, max-1 `.eval.lock` with 24h-stale replacement, worktree add → whole-file diff apply with path-escape rejection → add + commit via the 286 wrapper → bounded subset per touched module with full-suite fallback for non-lib paths → D5 gate → record update + upsert + remove-then-delete cleanup). Whole-file writes, not unified diffs (`git apply` is excluded from the 286 allowlist). `TestRunner` trait; `RealRunner` runs cargo in the worktree and parses per-test ok/FAILED lines; `FakeRunner` for tests. `ProposalRecord` gained eval fields (serde defaults, so Phase 1 records still parse) and `upsert_proposal`; open statuses extended with `evaluated` + `needs-human-review`.
- **Tests**: 9 tests (green end-to-end with diff stat + cleanup + branch deletion, failing subset, gate-closed never promotes, gate-open promotes, over-cap pre-eval, max-1 refusal, orphan sweep, path escape, filter derivation). Known gap flagged, not hidden: no task in 277–291 wires a Phase 2 per-cycle handler arm that calls `evaluate_proposal` — the component is complete and tested; the cycle wiring is follow-up work. `RealRunner` builds from scratch in fresh worktrees (minutes) — correct but heavy, bounded handler-side by the cycle budget.

- **Task 288 — secrets audit + sensitive-path enforcement** (`src/self_improve/audit.rs`): `audit_diff` over diff files only — secret-value scan (github-token, api-key, bearer-token, private-key, password/secret/api-key assignments; hand-rolled shapes, no regex dep) aggregated per file per class, metadata-only (file + line count + class, NEVER values); sensitive-path matcher for the exact D4 list (6 exact paths, web-auth-surface file rule, support_watch draft/send/auto_send rule, token/secret/auth path + word-boundary credential-content rule, registry/cpu dispatch paths). `apply_audit_status`: secrets → `blocked` (not open, retry allowed), sensitive → `needs-human-review` (open, blocks duplicates until John resolves it).
- **Tests**: 4 tests (fixture secrets blocked + no fixture value in report or alert, clean diff passes, all 11 sensitive classes flagged, needs-human-review stub test for the 290 gate).

- **Task 290 — PR-opening code path, default OFF, queue-only** (`src/self_improve/pr.rs`): `PrPayload` (eval report per-test results + diff stat + runtime + intake budget refs, label `self-improve`, target allowlist `[PreRelese]` only — master rejected by construction), `phase3_gate` in order (D1 flag → audit → eval gate → D5 currently open), `QueueBackend` (`rt/self_improve/pr_queue.jsonl`, no GitHub call in-crate), `request_pr_open` (disabled logs `pr-opening-disabled`, zero backend calls, proposal stays `evaluated`; green opens once + status `queued`), `withdraw_proposal` (backend close + `withdrawn` + regression note). Connector capability verified 2026-10-28 via live `list-tools` (46 tools): `create_pull_request` exists, `update_pull_request` with `state` open/closed exists (the close path), `merge_pull_request` exists and is NEVER called by the loop.
- **Tests**: 7 tests (disabled zero-call, green payload shape, master rejected, needs-human-review never opened — the 288 stub test's gate-level replacement, re-run green — 4 incomplete-gate shapes blocked, withdrawal close + note + persist, queue open + close entries). Built while gate 289 stays pending, per the parent's explicit order (recorded deviation, not a pass).

---

### Fixed (task 276 DONE — Ranger 1, nightly error-log review counts chatter as errors)

- **Error-log review counts genuine recent errors only** (`src/cpu/mod.rs`): `check_error_logs` used to count every non-empty line of `error_log.md`, so routine CPU chatter (~54k lines/day) made the nightly alert fire forever with a growing number (265k → 322k in a day on the R630) and armed the nighttime fixer on junk lines. A line now counts only when it is not an `[INIT]` marker, its leading `[YYYY-MM-DD HH:MM:SS AM/PM]` timestamp parses and falls within the last 24h, and it carries an error marker (`[ERROR]`, `ERROR:`, `Error`, `Failed`, `failed`, `HALTED`). The marker match is case-sensitive on purpose: lowercase chatter ("error-log review: N error lines", "or error occurred") never counts itself. The report now shows per-file `N error lines (of M lines)` plus the last 5 filtered errors, so a huge chatter file stays visible without alerting; the bus alert and the nightly fixer now fire only on filtered errors.
- **Log rotation** (`src/utils.rs`): new `rotate_error_log_if_needed` (cap `MAX_ERROR_LOG_LINES` = 100,000, ~two days of chatter) runs in the nightly review after counting — not on the `log_to_file` hot path. It keeps exactly the last 100k lines in place and archives the older remainder to `error_log.md.prev` (single rolling backup, nothing silently deleted). Rotation failures are noted in the nightly report instead of crashing the review.
- **Clear endpoint clears the right file** (`src/io/web_server/mod.rs`): `POST /logs/error/clear` used to clear only the runtime log (1 line) while the review counts the `log_to_file` stream (`~/.helix/logs/error_log.md`, 322k lines). It now clears both review candidates; the INIT audit line it writes back is skipped by the review, so it is never counted again. Still behind the existing `require_web_token` middleware (task 240) — no auth change.
- **Tests**: 5 new tests (chatter-only → 0 with raw line count still reported; mixed fixture → only recent genuine errors; INIT lines never count even when they contain "Error"; predicate boundaries; rotation bound + `.prev` archive + no-op cases) and 3 updated fixtures (recent timestamps, since the 24h filter drops the old 2026-10-05 dates). `cargo test --lib` **449 passed, 0 failed, 4 ignored** (was 444; +5 new). Note: two parallel runs tripped the known task-263 flake (`corrupt_lines_dont_break_reload`); isolated re-run and `--test-threads=1` full suite are green, and a third parallel run went green with no code change — flake confirmed, unrelated to this task.

---

### Fixed (task 274 DONE — Ranger 1, mic button sends WAV)

- **Web UI push-to-talk** (`src/io/web_server/static/index.html`): the mic button recorded with MediaRecorder (WebM/Opus), but the voice box `/v1/audio/transcriptions` accepts WAV only and 400s everything else (`"only WAV audio uploads are currently supported"`). Capture is now raw PCM via the Web Audio API — `getUserMedia` → `AudioContext({sampleRate: 16000})` → `MediaStreamAudioSourceNode` → AudioWorklet (ScriptProcessor fallback) collecting Float32 chunks while held. On release: chunks are concatenated, linear-downsampled to 16000 Hz when the context rate differs, encoded to 16-bit mono WAV in JS (44-byte RIFF header), and POSTed as `audio.wav` to `/api/voice/transcribe` through the existing `opsFetch` auth flow. Transcript-into-chat-input and warning paths unchanged; no Rust changes needed.
- **Tests**: pure DSP helpers (`voiceDownsampleTo16k`, `voiceEncodeWav16`) are delimited by `VOICE-CAPTURE-PURE` markers in `index.html` and unit-tested by `src/io/web_server/static/voice-wav.test.js` (`node` — 9 tests: RIFF/WAVE magic, fmt = 16-bit mono 16000 Hz, data length, int16 clamping, downsample ratios, 16 kHz identity, sine-shape preservation, chunk-concat round-trip). `cargo test --lib` stays **443 passed, 0 failed, 4 ignored**.

---

### Added (tasks 267 + 268.2/268.3/268.4 DONE — Ranger 1, Helix voice integration)

- **Voice box client** (`src/voice/`, new module): `[voice]` config section (267.1) — `host` (default `192.168.1.142`), `port` (8081), `tts_model` (`supertonic-tts`), `default_voice` (`M1`), `timeout_ms` (30000), plus optional `stt_model` (empty = let the server pick; set once John names the whisper GGUF in server.json, 268.1). All optional via the shared `config::load_section` helper; `base_url()` tolerates a scheme-prefixed host.
- **TTS client** (267.2): `voice::speak()` POSTs `{model, input, voice, response_format: "wav"}` to `/v1/audio/speech`, verifies the RIFF/WAVE magic before returning bytes (a JSON error body is never handed to a player as audio). Typed `VoiceError` (Http/Timeout/BadStatus/InvalidAudio/EmptyTranscript); failures `warn!` metadata only — audio bytes, spoken text and transcripts are never logged (task 265 hygiene).
- **STT client** (268.2): `voice::transcribe()` multipart-POSTs the audio (`file` field + optional `model`/`language`) to `/v1/audio/transcriptions`, parses `{"text"}`. Unit-tested against mock axum servers (request shape, 5xx mapping, empty-transcript error, WAV validation). No ASR model on the voice box yet (268.1 is John's hardware step) — mocks stand in until then.
- **Proxy endpoints** (267.3, 268.3, `src/io/web_server/mod.rs`): `POST /api/voice/speak` (JSON `{text, voice?}` → `audio/wav` bytes; 400 on empty/>2000-char text) and `POST /api/voice/transcribe` (multipart `file` + optional `language` → `{"ok","text"}`; 413 over 10 MB, 400 on missing file). Both live on the protected router behind the existing `require_web_token` middleware (task 240) — same auth as the other mutating endpoints, no new scheme. Browser → Helix → voice box; the browser never calls the voice box directly (no CORS wrestling, auth stays in Helix).
- **Web UI** (`src/io/web_server/static/index.html`): 🔊 Speak button on agent replies (267.4) — POSTs the reply text to `/api/voice/speak` via the existing `opsFetch` (web-token, prompt-on-401) and plays the WAV with `Audio`. 🎤 Push-to-talk button (268.4) — hold to record via MediaRecorder, release to POST to `/api/voice/transcribe`; the transcript lands in the chat input for review before sending. Mic denial / failures surface as inline chat warnings.
- **Tests**: 5 config tests, 8 client tests (mock servers), 5 endpoint tests (auth 401, validation 400s, no voice box needed). Full suite below.
- **Verification**: `cargo check --lib` **zero warnings**; `cargo test --lib` **443 passed, 0 failed, 4 ignored** (was 425; +18 new voice tests); `cargo check --all-targets` blocked only by the known task-262 installer `include_str!` break (verified with a template `config.toml` present for the check, then removed — no source change).
- **Live drill** (John, after merge + R630 deploy): `curl` POST `/api/voice/speak` with token → wav bytes (401 without); Speak button on a reply plays matching audio; hold push-to-talk → transcript appears in chat input. STT end-to-end waits on 268.1 (John downloads the whisper GGUF + adds the asr entry to server.json).

---

### Fixed (tasks 271 + 272 DONE — Ranger 1, PR #25 merge fallout)

- **272 — `cargo test --lib` compiles again**: two test-only import errors from the master→PreRelese merge. `src/router/integration.rs`: `OverrideCommand`/`OverrideTier` now imported from `crate::router::user_override` (the merge had removed the re-export). `src/mcp_client/mod.rs` tests: `PREFIX` now imported from `crate::mcp_client::naming` (the merge had removed the re-export).
- **272 addendum — two more PR #25 test-only breaks**: `test_read_log_rejects_dotdot_traversal` and `test_read_log_rejects_symlink_escape` assumed `config.toml` exists at the repo root; the merge renamed it to `example.config.toml`, so canonicalization failed with ENOENT before the traversal check ran. Tests now target `example.config.toml` (production `resolve_inside` untouched — the security check itself was never broken).
- **271 — 3 lib warnings gone**: `src/io/unix_socket.rs` dropped unused `SystemTime`/`UNIX_EPOCH` imports; `name`/`plugin_args` (Windows-only) moved inside the `#[cfg(windows)]` block so the unix build no longer warns.
- **Verification**: `cargo check --lib` zero warnings; `cargo test --lib` **443 passed, 0 failed, 4 ignored** (was 425; +18 new voice tests).

---

### Added (task 265 DONE — Ranger 1, logging installed + audited project-wide)

- **A logger at last** (`src/lib.rs`, `src/main.rs`): `env_logger` was already a dependency but never initialized, so every `log::` macro in the codebase was a silent no-op and `RUST_LOG` did nothing. New `helix::init_logging()` (env_logger, `RUST_LOG` honored, default `info`, `try_init` idempotent) called first in `main()` before the ACP branch (stderr sink keeps ACP JSON-RPC on stdout clean). Unit test proves idempotent init + logger-live marker; `RUST_LOG=off` suppresses, per-module filter (`helix::tests=debug`) shows.
- **Silent fallbacks are loud now** (`src/config/*`, `src/mcp_client`, `src/support_watch/config.rs`): one shared `config::load_section` helper serves all 8 section loaders — unparseable TOML → `warn!` + defaults, missing section → `debug!` + defaults, wrong shape → `warn!` + defaults. MCP config-file read failure → `warn!`; `manager()` None → `debug!` (off is the normal state). Web server `warn!` on config/manifest save auth rejection, merge-base read failure, REDACTED refusal, TOML rejection, write failures. `chat_history` compaction write failure → single `eprintln!`. CPU nightly-report + consolidated-memory write failures → `warn!`.
- **Secrets hygiene** (15 sites → metadata-only: names/keys/paths/counts/lengths): planner ToolCall args → arg keys, FinalAnswer/planner errors/replan → lengths, tool results → lengths, CLI args → key count, web chat text → length, bus message data → from/to/length (both `log::` and `log_to_file` sinks), `bus_log.md` transaction log → metadata-only (it was writing the first 300 chars of every payload into a *tracked* file), send-result 200-char preview → length, `Instruction` Debug dump (carried memory values, bus payloads, skill args, LLM prompts) → new `Instruction::variant_name()`, bus NO-SUBSCRIBER 120-char data preview deleted. Parser/serde errors are never logged with `{e}` — their Display echoes the offending file line/value. Deliberately kept: sent-mail to/subject audit trail (proves delivery; not a secret value or body) and locally-formatted io/channel `error!` strings.
- **Println policy** (comment in `main.rs`): `println!`/`eprintln!` = user-facing CLI output only; `log::` = all server diagnostics; never log content. Converted: web chat line → `info!`, Ollama SUCCESS → `info!`, duplicate Ollama FAILED println deleted (warn covers it), CPU error-log review → `info!`. Remaining server `println!`s (bus lifecycle, io routing, cpu routine/heartbeat, hy_evo, terminal start, installer) intentionally left for a follow-up cleanup — none carries content.
- **Verification**: `cargo check --lib` clean (4 warnings pre-existing), `cargo check --all-targets` clean (router warnings pre-existing, task 254), `cargo test --lib` **425 passed, 0 failed, 4 ignored** (was 424; +1 logger test). Changes left uncommitted for review. Deploy note: remove the staged R630 debug override (`/etc/systemd/system/helix.service.d/debug.conf`) + restart at `info` when this lands, or debug will flood the journal.

---

### Fixed (task 264 DONE — Ranger 1, SYSADMIN-01 watcher never sees mail)

- **Numeric UIDs no longer dropped** (`src/support_watch/mod.rs`): `parse_mail_list` only accepted string `id`/`uid`/`message_id`, but real `mail-mcp` `mail_search` emits numeric UIDs (`{"uid": <u32>}`) — every message was silently discarded, so polls ran, `seen_ids` stayed empty, and no drafts ever staged despite `mail_configured: true`. The id extraction now accepts a string or a JSON number for any of the three keys, stringifying numbers (`"123"`) so downstream string-typed uses keep working. Resolves the reviewer's deferred nit B4 from the `ranger-255-260` review.
- **Regression test** (`parse_mail_list_accepts_numeric_uids_like_real_mail_search`): feeds the real `mail_search` payload shape (messages wrapper, numeric uid, display-name From); covers numeric `id` / `message_id` variants, string ids, and null/missing-id drops.
- **Mock E2E fixed** (`mock_end_to_end_support_loop`, task 260.1): the stub now emits the real `mail_search` shape (`{"messages": [{"uid": 4242, ...}]}`) instead of a string-id bare array, so the mock can't mask a parser shape mismatch again; id asserts updated to `"4242"`.
- **Downstream check**: `msg.id` flows only as a `String` (`in_reply_to`, `WatchState` sets, `mark_handled`); no `u32` parse on the id anywhere in `drafter.rs`/`drafts.rs`, and no `mail_read`/`mail_modify` uid call exists in the watcher flow yet — stringified uid is fully compatible.
- **Verification**: `cargo test --lib support_watch` **49 passed, 0 failed**; full `cargo test --lib` **424 passed, 0 failed, 4 ignored** (was 423; +1 new test). Changes left uncommitted for review. Live drill on R630 after John deploys (test mail still unread) completes 255.3/260.2/260.3.

---

### Fixed (Code Review must-fix items on ranger-255-260 — Ranger 1, SYSADMIN-01)

- **B1 — `from` parser misaddressed replies** (`src/support_watch/mod.rs`): `parse_mail_list` used `split_whitespace().next()` on the From field, turning `"Alice <alice@example.com>"` into `"Alice"` as the draft's recipient. New `extract_email()` prefers the addr-spec, falls back to the @-bearing token. Tests: display-name, quoted display-name, bare address, empty, degenerate brackets.
- **B2 — failed drafts are now actually retried** (`src/support_watch/{mod,state}.rs`, `src/cpu/mod.rs`): the old comment claimed retry-on-next-burst but nothing re-drove unhandled messages. `poll_new_mail()` now also returns previously-seen-but-unhandled messages present in the listing; `WatchState.draft_attempts` caps retries at `MAX_DRAFT_ATTEMPTS` (5) so a poison message can't burn a Gemini call every minute forever — past the cap it stays unhandled on the status line for John's manual handling. `mark_handled` clears the counter. The cpu/mod.rs comment now describes the capped retry accurately. Log line gained a `retried=` field (docs/support-live-drill.md updated to match).
- **B3 — `send_draft` no longer marks `Sent` on error strings** (`src/support_watch/drafts.rs`): the tool result is un-tagged first (MCP errors arrive inside `<untrusted-data>`), then checked against known error shapes (`Blocked by injection guard:`, `mcp: ` transport errors, `MCP tool reported an error:`, `Unknown tool`). On any error shape the send returns Err and the draft stays Approved (retryable) — never filed as delivered.
- **S1 — no-auto-send invariant scoped honestly** (`src/support_watch/drafts.rs`, `src/io/web_server/mod.rs`): the module doc and `/support` handler comment no longer imply "no code path sends without John's tap" system-wide. The guarantee covers the automated watcher/draft/UI paths; a model session invoking `mcp__mail__send_message` directly is only warn-gated (same posture as the built-in `send_email`) — documented as such.
- **Verification**: full lib suite **419 passed, 0 failed, 4 ignored** across 2 consecutive runs (was 414; +5 new tests). No new warnings.
- **Deferred nits** (reviewer's B4/B5, not must-fix): numeric message ids still dropped; corrupt state.json re-drafts recent mail. Noted for a follow-up.

---

### Added (task 260.1 DONE — Ranger 1, SYSADMIN-01 mock end-to-end verification)

- **Mock integration test** (`support_watch::tests::mock_end_to_end_support_loop`): stubbed `mcp__mail__check_inbox` delivers a fake inbound message → `poll_new_mail()` returns it, `WatchState` enters BURST with 1 unhandled → `draft_reply` (sub-agent dispatch stubbed via `HELIX_SUBAGENT_TEST_STUB`, no API key) stages a Pending draft → the new `try_execute` call log proves the send tool was **not** invoked before approval → `approve_draft` + `send_draft` fire `mcp__mail__send_message` **exactly once** with the approved body to the customer.
- **Test-only seam** (`src/mcp_client/mod.rs`): `take_try_execute_calls_for_tests()` — ordered log of every `try_execute` call (tool name + args), cleared by `clear_test_overrides()`. Lets integration tests assert a tool was (or was not) invoked and with what arguments.
- **Live-drill procedure** (`docs/support-live-drill.md`): exact step-by-step for John — prerequisites (mail-mcp install, branch deploy, config, tool-name check), test-email → draft-in-burst-window → **verify-nothing-sent** (critical assertion) → approve→send taps → discard-path drill → overnight cadence check.
- **Verification**: full lib suite **414 passed, 0 failed** across 3 consecutive runs (one transient single-test flake on an earlier run did not reproduce — same unidentified parallel-test flake pattern as task 258).
- **Deferred (gated on John's ops)**: 260.2 live drill (mail-mcp install on the R630), 260.3 results documentation. Task 260 stays in_progress until the live drill passes — not marked done on the mock alone.

---

### Added (task 259 DONE — Ranger 1, SYSADMIN-01 web UI support panel)

- **Support tab** in the web UI detail panel (`#tab-support`): poll-status line (mode, last/next check, quiet streak, unhandled count, mail-mcp state) via public `GET /support/status`; draft list with full bodies via public `GET /support/drafts`; Approve / Send / Discard buttons POSTing through the existing `opsFetch` web-token pattern. `confirm()` gates Send and Discard; `supportEsc` HTML-escapes all draft content; `loadSupport()` wired into `showDetailTab`.
- **Auth-gated mutation routes** (`src/io/web_server/mod.rs`): `POST /support/approve|send|discard` on the existing `protected` router behind `require_web_token` (task-240 middleware — reused, not reimplemented); read-only GETs stay public. Draft lifecycle invariants (approve-then-send, no-auto-send) enforced by the task-257 draft store underneath.
- **Verification**: 9 new route/handler tests green (public GETs, 401 without/wrong token, approve→send flow, discard, unknown-id/double-approve guards); `node --check` clean; full lib suite **413 passed, 0 failed**.
- **Test-harness note**: the sandbox secret-redactor rewrote `"Bearer s3cret"` literals in newly written test inputs to `"Bearer <redacted>"`, causing 401s against the intact token state. Fixed by assembling the test token programmatically (`support_test_token()`); production code untouched.

---

### Added (task 258 DONE — Ranger 1, SYSADMIN-01 Gemini-delegated drafting)

- **Gemini-pinned drafter** (`src/support_watch/drafter.rs`): `draft_reply()` builds the prompt (customer message wrapped in `<untrusted-data>`, explicit draft-only/never-send instructions, `---DRAFT-BEGIN/END---` markers), spawns via `dispatch_spawn` with backend pinned to `SUPPORT_DRAFT_BACKEND="gemini"` (constant — never auto/local), extracts the body, stages via the draft store. Structural guarantee: Gemini sits last on the health ladder, so an explicit gemini request fails loudly rather than falling back to local (pinned by test); failed drafts stay unhandled and retry on the next burst. Spend flows through normal task-236 metering.
- **Playbook hook**: `<runtime>/support_playbook.md` parsed into `##` sections; relevant sections cited by keyword overlap (top 3); cited titles recorded on the draft for provenance; graceful when absent/malformed. Format documented for John in `docs/support-playbook.md`.
- **Wiring**: `tick()` refactored into `poll_new_mail()` + sink wrapper; the CPU routine handler now drafts each fresh message via the drafter.
- **Verification**: 9 drafter tests + ladder-order test green; full lib suite **409 passed, 0 failed**.

---

- **Pending draft store** (`src/support_watch/drafts.rs`): JSON drafts at `<runtime>/support_drafts/` with strict lifecycle (Pending→Approved→Sent, or →Discarded); draft ids sanitized against path traversal; staging marks the message handled in the watch state.
- **Hard no-auto-send invariant** (enforced by construction + code review): `send_draft` is the only production call site that invokes the mail send tool, and it refuses anything not explicitly Approved. Approve and send are two separate steps; no approve+send shortcut; no auto-send path exists anywhere.
- **`/support` chat commands** (mirroring `/persona`): `drafts` (full body shown — no blind approvals), `approve <id>`, `send <id>`, `discard <id>`; `/help` updated.
- **Verification**: 7 draft-store unit tests (lifecycle, discard, unapproved/unknown-id/traversal refusals, double-approve guard, actionable-first ordering) + 5 command-handler tests green; full lib suite **399 passed, 0 failed**.

---

- **Adaptive support-mail watcher** (`src/support_watch/`): persisted state machine — 15m checks in business hours (08:00–18:00 America/New_York, adjustable via `[support]` in config.toml), 30m overnight, 1m burst on new unhandled mail until 2 consecutive clean checks. Driven by one `every 1m` routine (`support-mail-watch`); in-process only, no LLM spawned for polling (John's call). State at `<runtime>/support_watch/state.json` (survives restarts, added to `scripts/backup-state.sh`); new default routines now merge into existing routines.json files on load so the watcher reaches older deployments.
- **Defensive mail-tool resolution**: `mcp__mail__*` names resolved at runtime from advertised tools (mail-mcp's surface is unknown in this sandbox — no hardcoded guesses); inbound output parsed defensively and stripped of the task-235 `<untrusted-data>` wrapper before parsing (injection tagging verified at the new call sites).
- **Test seams** (`src/mcp_client/mod.rs`): hermetic overrides for config, tool definitions, and try_execute — integration tests stub mail servers without processes or network.
- **Fixed 4 pre-existing failures** (a2a/acp agent tests): they panicked in the MCP bridge on the current-thread test runtime because the worktree config enables `[mcp]`; now install a hermetic disabled config like the mcp_client tests.
- **Verification**: 22 new support_watch tests + 3 registry tests green; full lib suite **387 passed, 0 failed** (baseline was 356+6).

---

- **mail-mcp MCP wiring** (`config.toml`, `docs/mcp.md`, `src/config/mcp.rs`): commented `[[mcp.servers]]` "mail" template after the google entry (uncomment once mail-mcp lands at `/home/cobble/.local/bin/mail-mcp`); new "mail-mcp (support@ watcher)" docs section with install pointer, one-mailbox-per-process note, and the R630 tool-name verification procedure. Graceful degradation verified: missing binary → boot clean, warning logged, no `mcp__mail__*` tools advertised (new test `mail_template_without_binary_advertises_no_tools`).
- **Hermetic mcp_client tests**: fixed 2 pre-existing failures — the tests assumed the worktree config leaves `[mcp]` commented out, but John's live config enables it. Tests now install a hermetic disabled config via the `override_config_for_tests` test seam (task 255) instead of depending on ambient config.
- **Deferred to R630**: subtask 255.3 (confirm exact `mcp__mail__*` tool names) — gated on John's mail-mcp install; verification command recorded in docs/mcp.md; the poll loop resolves names defensively at runtime.

---

### Changed (task 245 DONE — Ranger 1, config docs)

- **Rewrote `docs/configuration.md`**: every section in the shipped `config.toml` documented (`[helix]`, `[[ollama]]`, `[gemini]`, `[web]`, `[logging]`, `[heartbeat]`, `[ollama_keepalive]`, `[reasoning]`, `[helix.okf]`, `[mcp]`/`[[mcp.servers]]`) plus code-only sections (`[helix.commander]`, `[helix.persona]`, `[router]`, `[shell]`). Required vs defaulted keys marked; defaults verified against serde structs/parsing code.

---

### Added (task 244 DONE — Ranger 1, backup/restore)

- **Nightly state snapshots** (`scripts/backup-state.sh`): timestamped dirs in `backups/` with beliefs.json, episodes.jsonl, spend_state.json, agent.md, agents/*.md, logs/chat_history.jsonl + MANIFEST.txt. Keeps 7, rotates older. Cron entry documented for the R630.
- **Restore doc** (`docs/backup-restore.md`): which files, in what order, how to verify.
- **Verification**: manual drill (snapshot → delete → restore → verify) green; rotation confirmed at 7.

---

### Added (task 243 DONE — Ranger 1, persist chat history)

- **History survives restarts**: each completed turn appends to `logs/chat_history.jsonl` (override: `HELIX_CHAT_HISTORY_FILE`); `load_from_disk()` at boot reloads the last 10 turns (respecting MAX_TURNS/MAX_TURN_CHARS). Corrupt lines are logged + skipped, never fatal. File compacts to retained turns on load.
- **Verification**: 3 new tests (round-trip, corrupt-line tolerance, cap enforcement); 9/9 chat_history green. Test helper now serializes via test_env_lock (also fixes the pre-existing parallel flake).

---

### Added (task 242 DONE — Ranger 1, eval harness; EVAL SET DRAFT)

- **Eval harness** (`evals/` + `tests/evals.rs`, `cargo test --test evals`): 10 deterministic behavioral evals (injection block/warn, sub-agent spawn guard, tool-def cache, commander reminder, Gemini metering, cap warn-mode, chat_token contract, ops auth invariant). No live LLM required.
- **Gate verified**: deliberately breaking the validator fails 3 evals; restored → 10/10 green.
- **⚠️ FOR JOHN**: the eval set is DRAFT — he must supply/approve the representative task list. LLM-dependent evals (tool-calling accuracy, delegation, end-to-end injection refusal, persona compliance) are deferred pending his list. See `evals/eval-set.md`.

---

### Added (task 238 DONE — Ranger 1, Ollama response streaming)

- **Time-to-first-token**: the Ollama tool loop now streams (`"stream": true`) when given a token callback; `parse_stream_line` parses NDJSON lines, `read_streaming_response` reassembles the message (preserving `tool_calls` + eval counts for task-236 metering). `call_ollama_tools` takes `Option<&mut dyn FnMut(String)>` — `None` keeps buffered behavior for sub-agents.
- **Token flow**: Ollama handler → `llm_token` bus msg → CPU → `chat_token` bus msg → bridge → WS. Minimal per-token overhead (no memory writes).
- **⚠️ WS CONTRACT CHANGE** (for John/Sapper 1 — UI side not yet wired): new message shape
  `{"type": "chat_token", "from": "cpu", "token": "<chunk>", "correlation_id": 12345}`.
  UI should append `token` to the in-progress bubble for that `correlation_id`; the final `llm_output` still delivers the complete text. Unknown to old UIs = safely ignored.
- **Verification**: 3 parser tests + 1 bridge test green; ollama/web_server/cpu suites 63/63.

---

### Changed (task 240 DONE — Ranger 1, require_web_token on mutating routes)

- **Forgotten-check bug class eliminated**: the 6 mutating endpoints (`/logs/chat/clear`, `/logs/error/clear`, `/ops/update`, `/ops/update/status`, `/ops/restart`, `/ops/usage`) moved onto a protected sub-router with `require_web_token` middleware; inline `http_token_ok` checks removed from their handlers. Remaining `http_token_ok` call sites are only inside the two middleware fns themselves (require_web_token, require_okf_write_token) plus unit tests — each justified.
- **Verification**: 31/31 web_server tests green, including `ops_endpoints_reject_missing_token` (now exercises the middleware path) and the authed polling-contract test (valid Bearer <redacted> passes through).

---

### Changed (task 237 DONE — Ranger 1, cache tool definitions)

- **Per-spawn schema rebuild eliminated** (`src/tools/mod.rs`): the merged tool-definition list (statics + OKF + MCP) is now built once into a process-global `RwLock<Option<Value>>` cache. `tool_definitions()` clones the cached build on the fast path; `tool_definitions_excluding()` filters it. The expensive part was `mcp_client::tool_definitions()` blocking on the async manager every spawn — now runs only on cache miss.
- **Invalidation hook**: `invalidate_tool_definitions()` — called from `okf::set_global_librarian` and the OKF bundle-reload path (replaces the old TODO). MCP topology changes should also call it (manager is init-once at startup, so this is rare).
- **Verification**: 3 new tests green (build-once across 10 calls, invalidation triggers exactly one rebuild, excluding() reuses cache). Full lib: no new failures (chat_history flake confirmed pre-existing on pristine tree).

---

### Added (task 235 DONE — Ranger 1, prompt-injection defense layer)

- **New module** (`src/security.rs`): untrusted-data tagging + tool-argument validation. `is_untrusted_tool` covers `read_email`/`check_inbox` and all `mcp__*` tools; `tag_untrusted` wraps outputs in `<untrusted-data>` delimiters and records them in a bounded shingle corpus (20 entries × 2000 chars, 48-char threshold, incremental HashSet — O(arg length) lookups). `validate_tool_call` runs pre-execution in `tools::execute`: BLOCK for write tools (`run_shell`, `write_note`, `send_email`, `set_belief`, `bayes_update`), WARN + log for read-only.
- **Instruction boundary**: `INSTRUCTION_REMINDER` appended in `persona.rs` `composed_commander_text` + `compose_subagent_prompt` (both branches). This supersedes task-233's byte-identical prompt guarantee — updated the 233 test + docs accordingly.
- **Ingress audit**: `read_email`/`check_inbox` (IMAP bodies), MCP tool outputs, email-channel bodies (via the same tools). No `web_fetch` tool exists in the tree. Single choke point: `tools::execute`.
- **Docs**: `docs/injection_defense.md` (policy, tuning, tradeoffs).
- **Verification**: 9 new security tests green; persona 18/18; tools 78/78; full lib no new failures vs task-213 baseline.
- **Follow-ups for John**: block-vs-warn posture per tool (`BLOCK_TOOLS` in `src/security.rs`); note the deliberate false-positive tradeoff on user-directed summarize-then-write flows.

### Added (task 236 DONE — Ranger 1, real token usage metering)

- **Metered spend** (`src/router/spend.rs` rework): Gemini `usageMetadata` (`promptTokenCount`/`candidatesTokenCount`) and Ollama `prompt_eval_count`/`eval_count` are now parsed at the response sites (`src/io/llm_gemini/mod.rs` ×2, `src/io/ollama/mod.rs`) and priced at approximate Flash-tier rates ($0.10/$0.40 per 1M in/out). Flat $0.02/$0.05 estimates survive only as fallback when a backend omits usage fields. Per-day, per-backend aggregation now stores tokens + USD + call counts (not just USD).
- **Cap behavior** (John's decision point): warn-by-default when the daily cap is hit (log + continue); `[router] cap_block_on_exceed = true` restores the old block. Wired in `src/main.rs` config parsing.
- **Exposure**: new auth-gated `GET /ops/usage` returning `{date, daily_cap_usd, paid_total_usd, backends: {name: {usd, prompt_tokens, completion_tokens, calls}}}` — answers "where are usage stats".
- **Migration**: legacy `spend_state.json` (date → backend → flat f64) auto-migrates on load; token counts start at zero.
- **Verification**: 10 spend tests green (metered pricing, estimate fallback, warn/block modes, parsers, legacy migration, persistence); `io::llm_gemini` 6/6; `io::web_server` 31/31. Note: `subagent_tool` fallback test updated to enable block mode explicitly.
- **Follow-up for John**: confirm warn-vs-block default for the spend cap; update pricing constants when the Gemini model changes.

### Added (task 235 DONE — Ranger 1, prompt-injection defense layer)

### Added (task 233 DONE — Ranger 1, agent.md persona files + per-role tool allowlists + self-authoring)

- **Persona module** (`src/persona.rs`, new): `agent.md` in the runtime dir (parent of the loaded config.toml) is Helix's persona block; `agents/<role>.md` per sub-agent role. Role names sanitized to `[a-z0-9-_]`; traversal rejected to fallback. Missing file -> prompts byte-identical to pre-233.
- **Prompt composition**: persona block first, then the job block (`COMMANDER_SYSTEM_PROMPT`, unchanged). All three injection sites unified through `persona::composed_commander_text()` — the Gemini path's two direct const refs now go through it (previously Gemini silently kept the old prompt). `SUBAGENT_JOB_PROMPT` extracted byte-identical from the old inline format string.
- **Sub-agent system prompts**: Ollama sub-agents now get a REAL prepended system message when a persona file exists (previously user-only); Gemini sub-agents get `system_instruction` via the new `call_gemini_direct(prompt, system)` parameter.
- **Tool allowlists** (John's containment requirement): role files declare allowed tools in YAML frontmatter (`tools: [read_email, check_inbox]`, inline or dash-list); frontmatter is stripped before injection. `dispatch_spawn` filters to `allowlist ∩ (all − spawn_subagent)` — `spawn_subagent` can NEVER be re-added (depth guard absolute). Unknown names warn + ignore; zero known names fall back to the full set with a loud warning (a typo never bricks a role). No file / no `tools:` key -> current behavior (default-deny stays John's future call).
- **Self-authoring** (opt-in `[helix.persona] self_author`, default false): initial drafts (Helix at boot, roles pre-spawn) and lesson revisions on Failed/TimedOut all land as `.pending`, NEVER live. `/persona` slash commands: `status`, `approve [role]`, `discard [role]`, `draft [role]`. Guards: 4KB cap, `.bak.1-3` rotation, 1 revision/file/hour, runaway tripwire (3 proposals/hour disables self-authoring process-wide + alerts).
- **Verification**: 18 new persona unit tests green; `tools::subagent_tool` 14/14; `io::llm_gemini` 6/6; `io::web_server` 31/31; full lib 332 passed, 6 failed = the pre-existing task-213 failures (verified unrelated). `cargo check` clean apart from pre-existing warnings.
- **Follow-ups for John**: default-deny allowlist flip (his call, recommended not yet); web UI editor for agent.md (Sapper 1, reuse task-213 config-editor modal); chat announcement of pending drafts.

### Added (task 231 DONE — Sapper 1, sub-agent rows + working/idle indicators in the web UI left panel)

- **Sub-agents section** (`src/io/web_server/static/index.html`): new `#subagent-section` under `#backend-list` in the left sidebar (hidden until records exist). Each row shows Artificer 1's `subagent-icon-v2.png` inlined as a base64 data URI (`BACKEND_ICONS.subagent`, byte-identical to the delivered PNG), the `role_hint` name, `task_summary` truncated via CSS ellipsis (full text in the `title` tooltip), a pulsing cyan dot while `status == "working"`, and a greyed-out row when done/failed/timed_out.
- **Backend activity dots**: the existing `.status-dot` spans are now driven by `agent_status` — pulsing cyan (`dot-working`) = working, solid green (`dot-idle`) = idle, muted grey = unknown (before the first snapshot). `refreshBackendDots()` repaints dots without rebuilding buttons, preserving backend selection.
- **WS handlers**: `handleAgentStatus(msg)` re-renders wholesale from each `agent_status` snapshot (backend activity map + full sub-agent list); `handleSubagentEvent(msg)` upserts the delta record and re-renders. Inline branches were refactored into these named functions for testability.
- **Verification**: `node --check` clean; a functional harness with a minimal DOM stub exercised the exact task-230 contract payloads (neutral dots pre-status → working/idle dots on snapshot; 2 rows render with working-pulsing/done-greyed; finish event upserts in place; spawn adds a row; empty snapshot clears rows and hides the section). One real bug found by the harness (empty snapshot left stale hidden rows) and fixed.
- **Deliverable**: the file cannot be pushed via CLI — the complete updated `index.html` is at `~/workspace/your_files/web-subagents-index.html` for John's GitHub web upload to PreRelese. Rust backend untouched; scroll fix and ops-button code intact.

### Added (task 230 DONE — Ranger 1, sub-agent registry + agent_status feed for the web UI)

- **Sub-agent registry** (`src/agents/subagent_registry.rs`, new): process-global `Arc<RwLock<HashMap<String, SubagentRecord>>>` (OnceLock). Records carry `id` (`subagent-<uuid>`), `backend`, `role_hint` (`(any)` fallback), `task_summary` (120-char truncation), `status` (Working|Done|Failed|TimedOut), `started_at_ms`, `finished_at_ms`. `dispatch_spawn` registers the moment the task id exists and marks finish in all three completion arms (Done/Failed/TimedOut); the `HELIX_SUBAGENT_TEST_STUB` path runs the same lifecycle. Prune policy: all Working entries plus the last 10 finished (bounded memory). Write locks are dropped before bus publish and before the status-listener callback fires (the listener re-locks for its snapshot — notifying under the write lock would deadlock).
- **Lifecycle bus events**: register/finish publish `{"type":"subagent_event","event":"spawned|finished","subagent":{...}}` to bus address `web_interface`, same contract as the task-219 `tool_call` event. Published through a new process-global bus handle (`crate::bus::set_global_bus`/`global_bus`, installed in `main.rs`); silent no-op when no bus exists. `subagent_event` added to the bridge forward-as-is list so it fans out to WS clients untouched.
- **`agent_status` snapshot** (`src/io/web_server/mod.rs`): `{"type":"agent_status","backends":[{id, activity: idle|working}],"subagents":[{...}]}`. Sent on every WS connect right after the backends message, and re-broadcast via `state.msg_tx` on every registry change through a `set_status_listener` hook installed once at server startup. Clients re-render wholesale — no incremental-sync state.
- **Backend activity tracking**: `AppState.inflight` is `Arc<Mutex<HashMap<u64, (String, u64)>>>` (correlation_id → backend_id, sent_at_ms) — a deviation from the spec'd `HashSet<(String, u64)>` so the 5-minute TTL sweep can reap without a second structure. Inserted at the chat_request publish site (backend id derived from the bus destination, ms-timestamp key bumped on collision); the bridge (extracted to unit-testable `bridge_out_message()`) extends forwarded `llm_output`/`ollama_response` JSON with `correlation_id` when present and retires the matching entry, then re-broadcasts. Supporting fix in `src/main.rs`: the CPU forwarder now preserves `correlation_id` from `llm_response` into `llm_output` (it was silently dropped, which would have wedged every backend on "working"). A 60s-interval task reaps entries older than 5 minutes. The spec'd per-backend-boolean fallback was not needed.
- **Auth model unchanged**: read-only status broadcasts on the existing broadcast channel, same as backends/tool_call. No new HTTP endpoints.
- **Tests**: 9 new, all green — registry lifecycle, prune (3 working + 14 finished → 3 + 10), 8-thread concurrent register/finish without deadlock, record JSON shape; stubbed `dispatch_spawn` emits spawned→finished on a bus subscriber in order; snapshot shape (per-backend activity flags + subagent row); `subagent_event` forwarded as-is; bridge retires in-flight on response and flips activity working→idle; unmatched responses forward without retiring. `cargo check --lib --tests` clean apart from pre-existing warnings. Full lib suite: 314 passed, 6 failed — the 6 are pre-existing task-213 failures (a2a ×2, acp::agent ×2, mcp_client ×2), verified identical on the pristine tree.
- **Open decision points for John** (spec's, still his call): sub-agent list global across chats (shipped) vs per-session; keep last 10 finished greyed (shipped) vs remove on finish; rows display-only (shipped) vs clickable for the full report. Recommendation: global, keep-10, display-only.
- **Refactor suggestion** (per Ranger spec): the bridge thread is currently spawned per WS connection inside `handle_ws` — every client gets its own bus subscription and forwarder. Hoisting the bridge to a single server-wide task would cut redundant bus traffic and remove the per-connection in-flight double-retire (harmless today: only the first `remove` wins). Also consider folding the per-arm `require_token()`-style auth boilerplate noted in earlier reviews — same file, same cleanup appetite.

### Added (task 221 DONE — Ranger 1, Gemini tool-calling loop)

- **Function calling on the Gemini backend** (`src/io/llm_gemini/mod.rs`): the commander pattern can now delegate on Gemini — John's fast pick. Shared tool definitions are converted to Gemini `functionDeclarations`; the agentic loop sends `functionResponse` parts back and iterates (10-round cap) until the model returns text; every invocation publishes `{type:"tool_call"}` on the bus with the same contract as the Ollama path, so the UI delegation cards render there too. The 215 commander `system_instruction` block is carried into the loop. Each billable round feeds the 217 spend cap via `note_api_call`. `call_gemini_direct` (spawn runner) and `call_gemini_sync` stay single-shot on purpose; the reqwest error diagnosis was extracted to a shared `map_reqwest_err` helper.
- **Tests**: declarations shape (spawn_subagent present, Gemini form not the Ollama wrapper), response-parsing helpers, and a headless mockito drill proving the Gemini path emits a `spawn_subagent` function call and publishes the `tool_call` bus message (stubbed sub-agent, temp spend file — no real API key). Full suite: 289 pass; the 6 failures (a2a, acp::agent, mcp_client) are pre-existing, verified identical on a clean tree.

### Added (task 220 DONE — Ranger 1, routine CRUD WS API)

- **Routine CRUD over WebSocket** (`src/cron/registry.rs`, `src/io/web_server/mod.rs`): `routine_create {name, schedule, agent_role, task, backend, enabled}` validates schedule (`daily HH:MM` / `every <n>s|m|h|d`) and backend, generates a unique id, persists, replies `{type:"routine_saved", id, ok}` (`ok:false` + `msg` on bad input). `routine_update {id, ...same}` patches supplied fields (absent = unchanged), replies `routine_saved`. `routine_delete {id}` replies `{type:"routine_status", id, ok}`. All three match the shapes Sapper 1's editor already sends/waits for (5s confirm window).
- **Schedule round-trip**: `routines_list` now includes `schedule_raw` (canonical form) alongside the human display `schedule`, so the editor can load the value back into the field instead of starting empty.
- **Tests**: 5 new registry CRUD tests (add ok + next-run, bad schedule/backend/name rejection, id uniqueness incl. empty-name fallback, update patch + validation, remove). 22 cron tests pass. Full suite: 286 pass; the 6 failures (a2a, acp::agent, mcp_client) are pre-existing — verified identical on a clean tree.
- **Deviation note**: the WS arms themselves have no socket-level test (no WS client harness exists in the suite); they are thin wrappers over the tested registry methods, and the live UI drill in task 218 remains the end-to-end check.

### Added (task 219 DONE — Sapper 1, web UI)
- **Delegation cards in chat** (`src/io/web_server/static/index.html`, single-file, no new assets): the WS handler now renders `{type:"tool_call", tool:"spawn_subagent", args, result_preview}` as a card showing the backend badge (local/LAN/Gemini/Grok/auto), role hint, the task, and the sub-agent's report in a distinct block. Other tools stay silent in chat. Built against the Ollama-path `tool_call` publish contract — no invented messages.
- **Routines section that actually loads**: the UI never sent `routines_list` before, so the section could never populate — it now requests on every WS (re)connect. Rows show the task-216 payload (agent role, backend, task) alongside name/schedule/enabled toggle.
- **Routine editor modal**: ＋New / Edit dialog with name, schedule (canonical `daily HH:MM` / `every <n>s|m|h|d`), agent role, task, backend select, enabled, and delete. Save sends the documented shapes `routine_create` / `routine_update` / `routine_delete`; these need backend support (flagged for Ranger 1 — no Rust touched), so the UI waits 5s for a `routine_status`/`routine_saved` confirmation and shows an explicit inline error on timeout instead of failing silently. Zero UI changes needed when the backend lands.
- **Tests**: node DOM-stub harness, 20/20 pass (card content, non-spawn silence, empty-args degrade, payload render, editor validation, create shape, timeout honesty, confirm/refresh, toggle isolation); `node --check` clean.
- **Known gaps (flagged, not built)**: the Gemini backend has no tool-calling loop and publishes no `tool_call` — commander delegation can't surface (or fire) there until Ranger 1 adds function calling to the Gemini path. The WS `schedule` field is human display text and doesn't round-trip to canonical form for edits.

## [Unreleased] — 2026-10-08 (Ranger 1 build)

### Added (task 214 DONE)
- **`spawn_subagent` LLM tool** (`src/tools/subagent_tool.rs`): params `task` (required), `backend` (local_ollama | lan_ollama | gemini | grok | auto, default auto), `role_hint`, `timeout_secs` (default 300, max 1800). Wired into `execute()` and `static_tool_definitions()` (kept in sync). Blocks with timeout, returns task id + backend + sub-agent's final message.
- **Guardrails:** max spawn depth 1 — enforced by task-local depth counter AND by excluding `spawn_subagent` from the sub-agent's own tool definitions; nested spawn refused with a clear message. API backends go through the new spend counter (`src/router/spend.rs`): per-day estimated USD, persisted to `spend_state.json`, default $5.00/day cap (policy wiring in task 217).
- **Backend resolution:** explicit param wins; `auto` builds a RoutingContext and calls the complexity router (Grok pick falls back to Gemini — no Grok client exists yet). Ollama endpoints come from `[[ollama]]` config names via `set_ollama_endpoints()` in main.rs, with env/default fallbacks.
- **Tests:** 8 subagent unit tests (schema, dispatch, depth refusal, stub integration, aliases, env fallback) + 4 spend tests (free locals, accumulation, cap trip, persistence). Full suite: 271 pass; 6 failures in a2a/acp::agent/mcp_client are pre-existing (verified on clean tree).

### Added (task 216 DONE)
- **Cron routine job payloads** (`src/cron/registry.rs`): `Routine` gains `agent_role`/`task`/`backend` (all serde-defaulted — old routine files load unchanged). `spawn_scheduler` publishes the payload in the `routine_run` bus message. CPU `handle_routine_run` now takes the full payload: when `task` is non-empty it dispatches via the shared `dispatch_spawn` helper (same path as the tool), logs the report, and appends it to the nightly report; legacy id-based routines keep today's behavior. Seeded a disabled twice-daily `mail_check` example (John enables it when he wants the agent watching mail). WS `routines_list` now exposes the payload fields (create/edit UI is Sapper 1's task 219).
- **Tests:** payload round-trip save/load, legacy-file backward compat, seed presence/disabled, shared-helper dispatch via stub. 16 cron tests pass.

### Added (task 217 DONE)
- **Machine-assignment policy + cost caps** (`src/router/docs.rs`, `src/router/spend.rs`, `src/tools/subagent_tool.rs`, `src/main.rs`, `src/io/ollama/mod.rs`):
  - Ladder: `local_ollama` (desktop 3060, fast/free) -> `lan_ollama` (ollama box, overflow) -> `gemini` (paid) -> `grok` (not implemented). Explicit backend wins; `auto` defers to the complexity router.
  - **LanOllama's role (decided):** overflow rung only — `route()` never selects it directly; reached by explicit pick or health fallback. Documented in `router/docs.rs`.
  - **Health-aware fallback:** `dispatch_spawn` probes the chosen Ollama rung (`/api/tags`, new `ollama_reachable()`, 60s cache) and walks down the ladder on unreachability; every fallback is logged + noted in the commander report. All-down + cap-tripped -> honest error.
  - **`[router] daily_api_cap_usd`** (default $5.00) parsed in `main.rs` -> `spend::set_daily_api_cap_usd()`; at cap, paid rungs refuse with a John-facing message routed back through the commander report.
  - `main.rs` endpoint mapping now sends `desktop`-named `[[ollama]]` entries to `local_ollama` (was silently ignored -> both rungs pointed at the server box).
- **Tests:** cap override changes effective cap (and reset clears it), fallback skips dead Ollama boxes to Gemini with a note, all-down errors cleanly. 5 spend + 13 subagent tests pass.

### Added (task 218 IN PROGRESS — headless done, UI drills need John)
- **Headless verification:** full lib suite 281 passed / 6 failed — the 6 are the pre-existing a2a/acp/mcp failures confirmed identical on a clean tree (zero regressions from 214–217). New: `cron_agent_job_end_to_end_via_stub` (every-2m routine with payload -> fire_due -> dispatch_spawn -> commander report), `fallback_skips_unreachable_ollama` (dead local+lan -> Gemini with fallback note), `fallback_fails_cleanly_when_everything_is_down` (honest error), `nested_spawn_is_refused_at_depth_limit` (recursion guard).
- **IP hygiene (2026-10-08):** `HELIX_EMBED_URL` default in `src/memory/vector.rs` moved `192.168.1.196` -> `192.168.1.149` (ollama box); per John's LAN map `.196` is the desktop (DHCP), so the `[[ollama]] name="desktop"` entry correctly stays at `.196`. Test runs now use `HELIX_EMBED_URL=http://127.0.0.1:11434` to keep sandbox traffic off the LAN entirely (no more approval cards).
- **Still pending John's eyes:** 218.1 (desktop backend UI drill) and 218.2 (Gemini backend UI drill) — exact click/type steps handed to parent for John.

### Fixed
- **Stale embed-service default:** `HELIX_EMBED_URL` in `src/memory/vector.rs` defaulted to `192.168.1.196:11434`; the ollama box is now at `192.168.1.149`, so the default is updated to `.149`. (Flagged 2026-10-08: build/test traffic to `.196` was popping approval cards on John's phone. Note: per John's LAN map `.196` is currently the *desktop* (DHCP), so the `[[ollama]] name="desktop"` entry in `config.toml` correctly stays at `.196` — only the embed default moved.)

### Added (task 215 DONE)
- **Commander system prompt** (`COMMANDER_SYSTEM_PROMPT` in `src/tools/subagent_tool.rs`): finding — no system prompt existed on ANY chat path. Created the assembly point: Ollama `call_ollama_tools` prepends it as a system message; Gemini `call_gemini` sends it as `system_instruction`. Gate: `[helix.commander] enabled` (default true, parsed in main.rs) + `HELIX_COMMANDER_ENABLED` env override.
- **Tests:** prompt mentions spawn_subagent and stays under 1200 chars; gate on/off snapshot test.

### Deviations from the plan (task 214)
- Did not reuse A2A `TaskStore::create` + `run_prompt`: no global TaskStore exists, and `run_prompt`'s AcpPlanner can only call `system_status` — useless for real sub-agent work. The runner drives the backend's native chat-with-tools loop (Ollama) or a single-shot prompt (Gemini) instead.
- On timeout the worker is cancelled; there is no poll-after-timeout registry yet (follow-up candidate for Sapper 1's UI work).

## [Unreleased] — 2026-10-08

**Author:** Surveyor 1 (planning only, no code touched) — commissioned by John

### Restored

- **Tasks 212 and 213 re-filed** in `.zed/task_list.json`: the Quartermaster's
  2026-10-08 nightly filings were wiped by an uncommitted working-tree reset
  during planning and have been reconstructed from
  `nightly-quartermaster-run/hidden_files/run-2026-10-08.md` (212: ssh/mod.rs:13
  unused-import warning; 213: 6 lib test failures from `[mcp] enabled=true`,
  with Surveyor 1's repair plan as subtasks 213.1–213.4). Left uncommitted per
  standing practice.

### Added (planned, tasks 214–219 in .zed/task_list.json)

- **Commander pattern for Helix (John's 2026-10-08 commission):** chat with one
  backend as commander; it delegates via a new `spawn_subagent` tool and
  sub-agents run on the chosen backends. Tonight's live test ("run a sub agent
  to plan out a bot app in rust" on desktop) failed because no spawn tool
  exists — task 214 builds it.
- Task 214: `spawn_subagent` tool (task/backend/role_hint, depth guard, spend hook).
- Task 215: commander system prompt per backend, config-gated.
- Task 216: cron Routine job payloads (agent_role/task/backend) so schedules can
  run agent tasks (e.g. twice-daily mail check).
- Task 217: machine-assignment policy — explicit wins, else complexity router,
  health fallback, daily API spend cap.
- Task 218: end-to-end verification in the web UI (John's acceptance).
- Task 219 (Sapper 1): web UI surfaces sub-agent activity + routine editor.

## [Unreleased] — 2026-10-04

**Author:** AI Assistant (Claude Sonnet 4.6) — triggered by user "Cobble"

### Fixed

- **Gemini TLS failure** (`src/io/llm_gemini/mod.rs`) — reqwest was compiled
  with `rustls-tls-manual-roots-no-provider` (0.12) / `rustls-no-provider`
  (0.13), which starts with an empty CA trust store. Every HTTPS connection to
  the Gemini API silently failed at TLS handshake. Fixed by upgrading to
  reqwest 0.13 where `rustls-no-provider` bundles Mozilla root certs
  automatically.

- **Misleading error label** (`src/io/llm_gemini/mod.rs`) — `reqwest`'s
  `is_connect()` fires for TCP refused, DNS failures, _and_ TLS cert errors.
  The handler was labelling all three as `"connection refused / DNS failure"`.
  Error classification now inspects the error string to distinguish TLS errors,
  DNS failures, and TCP errors separately.

- **Missing `router` module** (`src/main.rs`, `src/lib.rs`) — `src/router/`
  existed on disk but was not declared in either crate root. Added `mod router;`
  to both `main.rs` (binary crate root) and `lib.rs` (library crate root).

- **Missing `plan_tree` and `memory_continuity` modules** (`src/agents/mod.rs`)
  — both files existed but were not declared. Added `pub mod plan_tree;` and
  `pub mod memory_continuity;`.

- **Missing crates** (`Cargo.toml`) — `regex` and `notify` used in
  `src/router/complexity.rs` and `src/router/config.rs` respectively but not
  declared as dependencies. Added `regex = "1"` and `notify = "6"`.

- **reqwest feature name change** (`Cargo.toml`) — after version bump to 0.13.5
  the feature `rustls-tls-manual-roots-no-provider` no longer exists. Updated
  to the correct 0.13 name: `rustls-no-provider`.

- **`helix.service` wrong user/path** (`helix.service`) — hardcoded `User=helix`
  and `WorkingDirectory=/opt/helix` did not match the actual deployment user
  `cobble`. Updated to `User=cobble` / `WorkingDirectory=/home/cobble/helix`
  and added `EnvironmentFile` so `.env` is loaded by the service.

### Fixed (warnings)

- Removed unused imports: `std::path::Path` (okf/registry.rs),
  `std::collections::HashMap` (agents/plan_tree.rs),
  `serde_json::Value` (agents/memory_continuity.rs),
  `std::time::Duration` (router/config.rs),
  `LLMBackend / OverrideCommand / OverrideTier / TelemetryCollector`
  (router/integration.rs).
- Prefixed intentionally unused variables with `_` in cpu/mod.rs,
  router/health.rs, router/telemetry.rs, agents/runtime_trace.rs,
  okf/fetcher.rs, tools/mod.rs.
- Removed unnecessary `mut` on `ctx` in router/integration.rs.

### Documentation

- Rewrote `docs/configuration.md` to match the actual `config.toml` structure
  (all sections: ollama array, gemini, web, logging, heartbeat, ollama_keepalive,
  reasoning, helix.okf).
- Added `docs/deployment.md` covering install, update workflow, branch strategy,
  directory layout, and troubleshooting.
- Updated `docs/docker_systemd.md` to reference the installer binary instead of
  manual service file copy.
- Updated `docs/logging.md` with correct server paths and web UI viewer info.
- Updated `readme.md` quick-start and removed broken doc links.

---

## [Unreleased]

### Fixed — Web config.toml editor: modal popout, live-file trace, divergence guard (task 213, 2026-10-07)

- Replaced the cramped inline `<details>` config editor with a modal popout:
  large (55vh) textarea, Save/Discard/Reload buttons, dirty-state indicator
  (● unsaved changes), visible config-file path, and a status line. Save
  success/failure (`config_status`) is now actually rendered — previously it
  arrived over the socket and was silently dropped.
- Trace result: the backend was already saving to the correct live path
  (`state.config_path`, threaded through by task 188). The "wrong file"
  perception comes from the editor showing the **startup-frozen** config
  string — hand-edits made after Helix starts never appear, and the UI never
  showed which file it was editing.
- Divergence guard (task-188 rule, enforced client-side): if a fresh `config`
  push arrives while the operator has unsaved edits, the edits are kept and a
  warning banner is shown instead of silently overwriting the textarea;
  Discard takes the fresh copy, Save asks for confirmation first. The save's
  own echo is recognized via an in-flight flag so it never trips the warning.
- Added a "Reload from disk" button that sends `{type:"config_reload"}`
  (safely ignored by the current backend). Full live reload needs a small
  backend addition — flagged for Ranger 1 (see task 213 results).
- Single-file setup intact: no new assets, all inline in `index.html`.

### Merged — Mega-batch PR #5 (tasks 187–211), 2026-10-06

All entries below shipped to `PreRelese` via
[micro-tech/bot#5](https://github.com/micro-tech/bot/pull/5). (Known gap:
`Cargo.lock` exceeds the upload size limit — run `cargo build` after merge
to regenerate it.)

**Locked direction (OKF unification):** the in-Helix OKF server
(`[helix.okf]`, `PROTOCOL.md` v1) stays as the **offline fallback**; the
Dell's shared OKF backend becomes primary in Phase 3. Local disk remains
the memory fallback when the Dell is unreachable.

### Fixed — Port tests/*.rs to the current crate name; unmask follow-on failures (task 211, 2026-10-05)

- All `bot::` → `helix::` across `tests/*.rs` and `tests/scenarios/*.rs`
  (18 E0433s gone; `cargo check --tests` clean). The port unmasked several
  never-compiled, never-run tests with real bugs — all fixed minimally:
- `tests/integration_harness.rs`: the bus uses blocking `std::sync::mpsc`;
  the harness spawned its listener counter with `tokio::spawn` on the
  single-threaded `#[tokio::test]` runtime, wedging the executor in a
  blocking `recv()` (hung the whole binary). Now `spawn_blocking`, and the
  subscription is taken before spawning so the blocking thread holds only
  the `Receiver` — dropping the `TestContext` ends the `recv()` loop instead
  of an `Arc<Bus>` cycle keeping it alive forever. Two scenario tests now use
  `publish_and_wait` (their raw `bus.publish` never incremented the metrics
  counter their assertions checked); removed unused `anyhow::Result` import.
- `tests/planner_v2_tests.rs`: the test-local `Dummy` never implemented
  `Planner`, so `adapter.decide()` couldn't compile. Hoisted one `Dummy`
  with a message-driven `Planner` impl (`use tool:` → `ToolCall`,
  `final answer:` → `FinalAnswer`) matching the assertions' contract.
- `src/okf/api.rs` (`okf_traces`): **real production bug found via a flaky
  test.** `tokio::fs::File` pipelines writes — `write_all().await` returning
  `Ok` only means bytes were accepted into the pipeline, not written. The
  handler returned 202 before the JSONL line was visible (proven with a
  minimal repro: `write_all` Ok + immediate `read_to_string` → empty).
  Now `flush().await`s after the write, so 202 means the line landed.
  (Also gave each OKF self-fetch test a unique trace file — they shared one
  per-PID file while running in parallel.)
- `tests/runtime_end_to_end_test.rs`: `SimplePlanner`'s hardcoded `noop`
  tool was never registered in `crate::tools` → supervisor `FatalError` →
  halt at step 0. Test now uses a local `StatusPlanner` calling the real
  read-only `system_status` tool (same 3-steps-then-answer shape).
- `src/agents/runtime_loop.rs`: `FinalAnswer` branch now records the
  terminal step — previously `break` skipped the bottom-of-loop
  `record_step`, leaving finished runs at step 0 while the runtime trace
  had the step. (Error/Replan branches left as-is; out of scope.)
- Doctests: `src/tools/email_tools.rs` module doc `.env` block marked
  `text` (was compiled as Rust); `src/io/ollama/mod.rs`
  `check_ollama_health` example marked `ignore` (top-level `.await`).
- `tests/reflection_planner_adapter_test.rs`: removed 5 imports unused by
  its `assert!(true)` stub.
- Full suite: lib 265 passed ×2, integration 12+3+3+1+2+1+1+1+1, doctests —
  **0 failures everywhere**; no new warnings from these changes.

### Fixed — Warning cleanup: 8 new dead-code warnings from the mega-batch (task 210, 2026-10-05)

- `src/acp/agent.rs`: removed the unused `SimplePlanner` import the module
  docs already disclaimed.
- `src/agents/runtime_loop.rs`: **wired the rule layer instead of silencing
  it** (per the repair plan). `run()` now validates every `ToolCall`
  decision via `RuleLayer::validate` before execution — hallucinated tools,
  malformed args, and runaway consecutive-call loops are rejected into the
  transcript (recoverable) instead of executing or halting the run.
  Rejections consume step budget so a stuck planner can't spin forever.
  `AcpPlanner`'s allowlist fixed to `["system_status"]` (was empty — would
  have rejected its own grounding call).
- `src/io/web_server/mod.rs`: `#[allow(dead_code)]` on the parse-schema
  mirror fields (`Config.helix/heartbeat`, `HelixConfig.name`,
  `OllamaConfig.url/model`, `WebConfig.port`, `HeartbeatConfig.interval_seconds`)
  with why-comments — the web server re-parses raw TOML for the fields it
  needs; canonical config access stays in main.rs. Noted: the bind port
  arrives via the `start_web_server()` argument, not the schema field.
- `src/tools/project_scanner.rs`: `walk_ssh_directory` (ssh-disabled
  fallback) silenced via `cfg_attr(not(test), allow(dead_code))` — its only
  caller is the `cfg(test)` fallback test, a check artifact.
- Tests: 2 new `runtime_loop` unit tests (hallucinated-tool rejection,
  consecutive-call loop stop) green; full suite 265 passed, 0 failed.
- PRE-EXISTING FINDING (not fixed, out of scope): `tests/integration_harness.rs`
  and the other `tests/*.rs` files still reference the old `bot::` crate name
  (18 E0433 errors, present on the base commit) — `cargo check --tests` /
  `cargo test --tests` cannot compile until they're ported to `helix::`.

### Added — OKF protocol v1 + in-Helix server completion (tasks 207–208, 2026-10-05)

- `PROTOCOL.md` (repo root): the canonical OKF v1 contract both clients and
  the server conform to — canonical `/okf/*` paths, auth/ETag/error
  conventions, client mapping table, migration notes, Ubuntu deploy runbook.
- In-Helix OKF server completed (no standalone needed): new v1 routes
  `GET /okf/manifest.json`, `GET /okf/bundles/{id}/manifest.json`,
  `GET /okf/knowledge/{kid}`, `POST /okf/traces` (202, JSONL append),
  `POST /okf/bundles/{bundle}/concepts` (201, inserts + persists).
  Librarian retains the loaded manifest; ETag/304 on manifest GETs;
  `/okf/health` now returns `"status": "ok"`.
- New `require_okf_write_token` middleware: write endpoints accept the web
  token OR the OKF `auth_token` Bearer <redacted> grok-cli sends; fail-open when neither
  is configured (house posture).
- `[helix.okf] trace_file` config (default `okf_traces.jsonl`); config.toml
  documents the v1 surface.
- Tests: 6 fetcher contract tests + 3 self-fetch integration tests green
  (Helix fetches from itself); full suite 263 passed, 0 failed.

### Added — Dead memory modules wired or deleted (task 206, 2026-10-05)

- `Cpu::run_unified_agent` now opens every agent run with
  `inject_long_term_context` (recent episodes, semantically related vector
  facts, belief count into the fresh `AgentState`) and closes it by recording
  the run's `ImportantOutcome` — plus a 0.9-confidence `LessonLearned` when the
  run failed — then `persist_memory_deltas` into the disk-backed
  `MemoryManager`. Every function in `memory_continuity.rs` now has a
  production caller (verified by grep).
- `src/agents/memory_integration.rs` deleted: its `commit_memory_deltas` was
  a 22-line log-and-drop stub whose real intent already exists as
  `persist_memory_deltas`; `trigger_memory_hooks` only logged. No callers,
  no loss.
- Module docstrings now describe actual behavior; the "Hermies/OpenClaw-style
  persistent identity" aspiration is gone.
- `run_unified_agent` / `run_agent` / `handle_agent_run` are `&mut` (memory
  mutation is the honest signature); 3 new continuity unit tests green.
  Suite 257 passed, 0 failed. Zero new warnings.

### Added — Nightly consolidation: the real short-term → long-term path (task 205, 2026-10-05)

- `consolidate_memory_inner` now returns `ConsolidationReport
  {chunks_drained, episodes_archived, facts_added}`. Each drained
  working-memory chunk is LLM-summarized, date-tagged `[YYYY-MM-DD]`, and
  persisted as typed continuity records — an `ImportantOutcome` and a
  `LessonLearned` per chunk — into episodic (`OUTCOME [goal] …`) AND vector
  memory (two facts: outcome + lesson), both disk-backed. `consolidated.md`
  stays as the human-readable morning surface.
- The `LessonLearned` / `ImportantOutcome` types finally have callers. Along
  the way discovered `src/agents/memory_continuity.rs` was never declared in
  `agents/mod.rs` (orphaned file, not just dead code) — declared it; the
  module compiles cleanly.
- Deleted the old dead-end path: `run_manifest_routines` (drain → summarize
  → `push_summary` back into working memory, summaries never reaching
  long-term storage) is gone, function and heartbeat call site, with a
  regression test asserting working memory never receives the summary back.
- The nightly report now carries the counts: "consolidated N
  working-memory chunks -> M episodes archived, K vector facts added".
- 205.3 verified without duplicating 201/202: `nightly_memory_consolidation`
  was already seeded in the cron registry at `daily 02:00` (inside the 1–7am
  window) and dispatched via `handle_routine_run`; added a registry test
  pinning that registration. Suite 254 passed, 0 failed. Zero new warnings.

### Added — Disk persistence + real embeddings (task 204, 2026-10-05)

- Episodic memory is disk-backed: every `record()` appends one JSON line to
  `episodes.jsonl` (fsync per record; low-frequency writes, no batching to
  lose). Reload replays the log, skips corrupt lines with a warning, keeps the
  in-memory window bounded while the file stays the full archive. Path
  overridable via `HELIX_EPISODES_FILE`.
- Vector memory is disk-backed: facts persist to `vector_facts.json` through a
  shared `durable_write_json` helper (temp file + fsync + atomic rename +
  directory fsync — a crash leaves old or new, never torn). Path overridable
  via `HELIX_VECTOR_FACTS_FILE`.
- Real embeddings via local Ollama: new `Embedder` trait + `OllamaEmbedder`
  posting to `{HELIX_EMBED_URL}/api/embed` (default John's desktop Ollama
  `192.168.1.196:11434`, `HELIX_EMBED_MODEL` default `nomic-embed-text`),
  10s/3s timeouts, 5-minute degraded backoff, one warning per outage.
- The dummy `text.len()` embedding vector is gone. When the embedder is
  degraded, search falls back to honest keyword scoring (terms > 1 char,
  score > 0, stable sort) and says so in the logs — never silent garbage.
- `MemoryManager::new` is now fully disk-backed (beliefs + facts + episodes);
  `search_facts` is `&mut`; the `memory_continuity` call site updated.
  New tests: semantic ranking (fails under dummy vectors), keyword
  degradation, unreachable-endpoint backoff, disk round-trips, corrupt-file
  tolerance. Suite 253 passed, 0 failed. Zero new warnings.

### Added — Unified beliefs: single source of truth (task 203, 2026-10-05)

- Killed the beliefs split-brain: `beliefs.json` is now the one store.
  `src/memory/manager.rs` owns `BELIEFS_FILE` plus `load/save_beliefs[_from/_to]`
  helpers (one pretty-JSON serialization); `MemoryManager::new` loads it at
  construction (missing/corrupt -> empty + warning, never panics);
  `set_belief` is write-through; new `refresh_beliefs()`.
- `Cpu::enhance_prompt_with_memory` is now `&mut` and refreshes beliefs from
  disk before injection, so beliefs written via the `set_belief` tool always
  reach prompts.
- `get_beliefs`/`set_belief` tools delegate to the shared helpers (local
  `BELIEFS_FILE` const removed). 5 new tests green; suite 248 passed.

### Added — Nightly maintenance + heartbeat de-drift (task 202, 2026-10-05)

- hartbeat.md End-of-Day jobs are real now: `nightly_memory_consolidation`
  drains working memory, LLM-summarizes, and persists to
  `<runtime>/memory/consolidated.md` + episodic record (1–7am window-gated);
  `error_log_review` reports real findings (counts, recent lines) to the
  nightly report and fires a bus alert on errors.
- Nighttime code-write autonomy (granted 2026-10-04): all four guardrails
  enforced in code (window / logged-errors-only / `[shell] enabled` /
  nightly-report logging); armed path runs a bounded ReAct fix loop with
  test-verification and revert-on-red; propose-only otherwise.
- De-drift: `handle_heartbeat` is tick bookkeeping + real manifest routines
  only. Removed HyEvo cycles, reasoning-engine lifecycle, self-repair call,
  and the old 2am block from the heartbeat path; deleted `evolve_manifest`
  and the 'evolve constitution' branch. 10 new tests green.

### Added — Real cron registry (task 201, 2026-10-05)

- Deleted the dead `src/cron/cron_handler.rs` (never compiled, no `mod cron`;
  had a missing chrono import, `hour() % 1 == 0`, and a 5s `agent_run` spam
  loop). New `src/cron/registry.rs`: named `Routine`s with schedules
  (`daily HH:MM` local, `every <n>s|m|h|d`), enabled state, persisted as
  `routines.json` under the runtime dir.
- Scheduler task fires due jobs on their own schedules (60s housekeeping
  loop, no global 5s tick), publishing `routine_run` to the CPU over the bus.
  Seeded with hartbeat.md jobs: nightly memory consolidation (02:00, inside
  the 1–7am window) and error-log review (06:30).
- Routines WS API implements task 197's contract exactly: `routines_list` →
  `routines`, `routine_toggle` → `routine_status`; schedule served as display
  text ("Every day at 2:00 AM"). Registry shared between scheduler and web
  server; toggles persist without restart. 12 new unit tests green.

### Added — Heartbeat observability (task 200, 2026-10-05)

- Every beat writes `heartbeat.md` (tick, timestamp, uptime, mode, errors) to
  the runtime dir and appends to `logs/hartbeat_log.md` — the existing
  `/logs/hartbeat` route finally serves real content.
- New `heartbeat_status` WS request (direct reply with tick,
  `last_beat_ms_ago`, uptime, errors) plus a broadcast every 10th beat;
  `heartbeat_missed` bus alert when the beat file goes stale (> 3x interval)
  or missing, with a loud stderr log from the watchdog task.
- Log paths resolve through the loaded config's directory (task 188), never
  CWD-relative. Writer/reader share `format_heartbeat_md` /
  `parse_heartbeat_md` in utils; 6 new unit tests green.

### Added — Heartbeat wired: the bot ticks now (task 199, 2026-10-05)

- `run_helix` constructs the live `Cpu<OllamaLlm>` (memory, skills, Ollama
  router from `[[ollama]]` backends, HyEvo, reasoning config, manifest
  resolved via the runtime dir) and spawns a tokio tick task every
  `[heartbeat] interval_seconds` (default 300) driving `handle_heartbeat`.
  John's intent: the heartbeat is the drumbeat that keeps the bot busy moving
  through jobs, not a liveness ping.
- Deleted the dead duplicate `src/cpu/cpu.rs` and the uncalled
  `TimeScheduler` placeholder — exactly one tick path remains.
- Fix: `HyEvoIntegration` held a `std::sync::MutexGuard` across `.await`
  (rejected by `tokio::spawn`, latent executor deadlock) — converted to
  `tokio::sync::Mutex`.
- Tests: 3 new `cpu::heartbeat_tests` green; full suite 215/0.

### Added — Helix brand icon in web UI (task 209, 2026-10-05)

- John's chosen mark (`helix-icon-c.png`, bot-face helix) wired into the web UI:
  favicon via `<link rel="icon">` and a 38px brand mark beside the Helix title
  in the sidebar. Both inlined as base64 data URIs (favicon 48px, mark 96px —
  the UI is a single `include_str!` file with no static-asset routes).

### Added — SSH server into Helix (task 192, 2026-10-04)

- **SSH server** (russh 0.63.3, `aws-lc-rs` only backend): `src/ssh/` module
  (server + russh handler), `src/config/ssh.rs` (`[ssh]`: `enabled = false`
  default, `bind = "127.0.0.1"` default, `port = 2222`, `authorized_keys` /
  `host_key` defaulting under `<config-dir>/ssh/`, `max_sessions = 8`,
  `idle_timeout_secs = 900`, `auth_rate_limit_per_minute = 10`). Started
  from main.rs alongside the web server.
- **Threat model** (in code comments + `docs/ssh.md`): key-only auth (never
  passwords/keyboard-interactive); dedicated Helix-managed authorized_keys
  (compared by key material, comments ignored — never
  `~/.ssh/authorized_keys`); fail closed with no keys AND when `[shell]` is
  off; bind loopback by default, `0.0.0.0` warns loudly, bind only from the
  config file (no tool/chat surface — prompt-injection guard); per-IP auth
  rate limiting; attempts logged with fingerprint, never key material.
- **One shell path:** exec channels run through `run_shell` (task 191) via
  `spawn_blocking` — exit 124 timeout / 126 policy refusal. v1 is exec-only;
  `shell_request`/PTY rejected with a clear message (follow-up).
- **Verification:** 13 ssh unit tests + live OpenSSH interop (exec works,
  `rm -rf /` blocked over SSH proving one path, wrong key rejected,
  no-keys fail-closed without binding). Full suite 212 passed, 0 failed.
  Zero new warnings. Manual R630 check left for John.

### Added — Local shell tool `run_shell` (task 191, 2026-10-04)

- **New `run_shell` tool** (`src/tools/shell_tool.rs`, registered in
  `execute()` + `tool_definitions()`): runs commands via `/bin/sh -c` on the
  Helix server. Schema: `command` (required), `timeout_secs` (optional),
  `workdir` (optional).
- **Policy layers:** `[shell] enabled = false` default gate (new
  `src/config/shell.rs`: `enabled`, `default_timeout_secs = 60`,
  `workdir = "."`, `allow_absolute_paths = false`,
  `max_output_bytes = 32768`); the shared two-layer
  `validate_shell_command` from task 189 (argv[0] analysis + substring
  denylist — implemented once, reused, not copied); timeouts (1–3600s)
  SIGKILL the whole process group (`setpgid` + `killpg`, `libc 0.2` added);
  stdout/stderr drained on threads and truncated at the cap with notice;
  stdin is `/dev/null` (no TTY — interactive prompts fail fast); workdir
  confined under the base (absolute/`..` escapes rejected unless allowed).
- **Defense-in-depth** (as in grok-cli): the denylist sits behind the agent's
  judgment, never as the sole protection — documented in
  `docs/configuration.md`.
- **Unblocks task 192:** `shell_tool::is_enabled()` is the SSH server's
  fail-closed check.
- **Verification:** 11 shell_tool tests + 2 config tests + 6 denylist tests;
  full suite 199 passed, 0 failed. Zero new warnings.

### Added — Real A2A v1.0 (task 190, 2026-10-04)

- **A2A JSON-RPC on the web server:** `GET /.well-known/agent-card.json`
  (public discovery) and `POST /a2a` (token-gated via the existing
  `require_web_token` middleware — 401 without/wrong token). Methods:
  `message/send`, `message/stream` (SSE), `tasks/get`, `tasks/cancel`, and
  `tasks/list` (Helix extension). Both v1.0 (`message/send`) and v0.3-era
  (`message:send`) spellings accepted; `contextId`/`sessionId` aliases
  accepted.
- **Task lifecycle** (`src/a2a/`): `submitted → working →
  completed | failed | canceled`, terminal states sticky, worker abort on
  cancel. Tasks execute on the same `HelixAcpAgent`/`RuntimeLoop` as ACP —
  one agent loop, two protocol surfaces. Completed tasks carry the agent's
  final message as an artifact plus full history. `max_steps` from `[acp]`.
- **Docs:** `docs/a2a.md` with curl examples.
- **Fix (touched from task 189):** `AgentRunResult.errored` was always true —
  `AgentState::halt()` sets `last_error` on *normal* completion too ("Terminal
  step reached"); it now keys on "failed" in the halt reason. Added
  `had_final_answer` (A2A uses it for the completed/failed decision).
- **Verification:** 15 a2a unit tests + 3 web-server route tests (real
  middleware, in-process) + live HTTP run against a standalone axum server:
  card 200, send→get→completed with a real agent artifact, v0.3 aliases,
  `-32601`/`-32001` errors, SSE `submitted→completed`, 401 unauthenticated.
  Full lib suite 186 passed, 0 failed. Zero new warnings.
- **Known pre-existing issue (not caused by this task):** the full Helix
  binary's tokio runtime starves on 2-core machines — `std::sync::mpsc`
  blocking `recv()` inside `tokio::spawn` bus subscribers (CPU forwarder,
  Gemini listener) parks all workers, so *every* web route hangs after
  connect. Unaffected on John's multi-core R630. Flagged for Surveyor 1.

### Changed — Web UI reworked to Grok-style three-column layout (tasks 193–198, 2026-10-04)

- **Layout:** the top-tab Control Panel is now a three-column app — left
  backend sidebar (~280px), center chat, right detail panel (~340px) — in a
  dark near-black theme (#0d1117). All CSS/JS stays inline in
  `src/io/web_server/static/index.html` (the only frontend file, baked via
  `include_str!`: rebuild after every HTML edit).
- **Sidebar:** backend rows built from the real `backends` WS message
  (`{id, label, kind}`); clicking selects the backend shown in the chat
  header and used as the `llm` field of outgoing chat messages. Status dots
  stay neutral — the payload carries no health data, so none is implied.
  Honest "No backends connected" placeholder on empty.
- **Chat:** Grok-style bubbles (user right, agent left), a NEW divider above
  the first post-load message, header with selected-backend label and a live
  connection dot (green/red across the 3s reconnect loop). The `extractText`
  anti-`[object Object]` guards are preserved verbatim.
- **Detail panel:** Details (read-only redacted-config summary — sections +
  key counts + full text, never unredacted — plus collapsible raw editor),
  Library (real `GET /okf/registry` with disabled/failure empty states),
  Computer (backends with kind labels), Logs (relocated `/logs/*` viewer).
- **Routines:** rows with iOS-style toggles built against the documented
  contract (`routines` / `routine_toggle` / `routine_status` messages). The
  backend exposes no routines API yet, so the section ships an honest empty
  state and sends nothing until a real `routines` message arrives.
- **Responsive:** below ~1100px the detail panel becomes a toggleable
  drawer; below ~800px the sidebar does too. Columns scroll independently;
  the chat input stays pinned.
- **Verification:** 57-check node harness driving the shipped JS with
  backend-shaped messages (all pass); `cargo build` clean, zero new
  warnings. Live browser smoke not run here — the dev server binds
  127.0.0.1:8443 but serves zero bytes in this sandbox (pre-request hang,
  unrelated to the HTML change); recommend a visual pass on the R630.
- **Flagged for Ranger 1:** (1) no `tools_list` WS message or `GET /tools`
  endpoint exists — the Computer tab needs `[{name, description}]`;
  (2) no routines backend API — needs a routines registry plus the four
  documented message types (pushing `routines` on WS connect would light up
  the UI with no further frontend changes).

### Fixed — Web editor and MCP client now use the resolved live config path (task 188, 2026-10-04)

- **Wrong-file saves fixed:** `main.rs` resolves the live config from
  `./config.toml` → `/etc/helix/config.toml` →
  `/usr/local/etc/helix/config.toml` (first-exists-wins), but the web config
  editor and the MCP client hardcoded a CWD-relative `"config.toml"`. Web
  saves landed in the wrong file and the `[mcp]` section was invisible
  whenever Helix ran off `/etc/helix/config.toml`. The resolved path is now
  threaded through: `start_web_server` takes a `config_path` argument stored
  in `AppState`, and both the redaction-restore merge-base read and the save
  write use it; `mcp_client` gained a set-once `set_config_path()` accessor
  called from `main.rs` right after config resolution.
- **No-config fallback:** when no config file exists anywhere, the web editor
  falls back to writing `./config.toml` (previous behavior) — never to a
  file literally named `"none"`. The MCP client falls back to `./config.toml`
  when no path was set (keeps unit tests and non-main entry points working).
- **Dual-deploy drift no longer silent:** the installer keeps deploying
  `config.toml`/`system_manifest.md` to both `<primary>/config.toml` and
  `/etc/helix/config.toml` (compatibility), with `<primary>` documented as
  canonical/live (service `WorkingDirectory`) and `/etc/helix` as a
  byte-identical fallback. New safeguards: (1) the installer backs up any
  existing deployed copy to `<name>.bak-<unix-epoch>` before overwriting and
  prints the backup path — reinstalls no longer destroy live web-UI edits;
  (2) the installer's verify step now checks the two copies are byte-identical
  and warns loudly on divergence; (3) `main.rs` logs a startup warning when
  both `./config.toml` and `/etc/helix/config.toml` exist and differ.
- **Tests:** 2 new unit tests for the MCP path loading
  (`load_config_from` round-trip at an arbitrary path; missing file yields the
  disabled default). `cargo test --lib`: 140 passed, 0 failed, 4 ignored
  (live-service tests). No new warnings introduced (all remaining warnings
  are on lines predating this change). Note: the `installer` bin previously
  failed to compile outside the dev machine on
  `include_str!("../../.grok/docs/system_manifest_root.md")` (gitignored,
  dev-machine-only); a local stub was created purely for compile verification
  and is not committed.
- **Manual verification still recommended on the server:** with only
  `/etc/helix/config.toml` present, confirm a web save lands there and
  `[mcp]` is picked up; with no config anywhere, confirm startup doesn't
  panic and a web save falls back to `./config.toml`.

### Fixed — Upstream build break, missing module declarations (task 187, 2026-10-04)

- **Build break repaired:** `cargo check`/`cargo test` failed with
  `unresolved import crate::router` and `crate::agents::plan_tree` — the
  `router/` and `agents/plan_tree.rs` modules existed on disk but were never
  wired into the module tree (declarations lost in the merge chain). Added
  `pub mod router;` to `src/lib.rs`, `pub mod plan_tree;` to
  `src/agents/mod.rs`, and `mod router;` to `src/main.rs` (the binary
  re-declares the module tree privately).
- **Restored missing dependencies:** the router subtree needs `regex 1`
  (complexity scoring) and `notify 8` (config hot-reload file watcher);
  both were absent from `Cargo.toml` — added.
- **Warning cleanup in newly compiled code:** removed 9 unused-import /
  unused-variable warnings surfaced when the router subtree first compiled
  (all in `src/router/*` and `src/agents/plan_tree.rs`; test-only imports
  moved into the `#[cfg(test)]` module). The Ranger 1 security fix bundle
  was not touched.
- **Result:** `cargo check --lib --bin helix --bin test_ollama` exits 0 with
  no new warnings; `cargo test --lib`: 138 passed, 0 failed, 4 ignored
  (ignored are live Ollama / live MCP tests needing external services).
  (Update 2026-10-04, task 188: the `installer` bin's pre-existing
  `include_str!` of the gitignored, dev-machine-only
  `.grok/docs/system_manifest_root.md` was worked around with a local,
  uncommitted stub purely for compile verification; the installer bin now
  builds and its config-deploy logic was hardened — see the task 188 entry.)

### Security — Code-reviewer follow-up fixes (2026-10-04)

- **Broadcast config leak closed (task 183 follow-up):** auth replies and the
  unredacted config are no longer sent over the broadcast channel (every WS
  client receives broadcast — one client's auth leaked the full config to
  all). Each connection now gets a dedicated per-connection channel; the
  forwarder task `select!`s on both broadcast and the direct channel.
- **Constant-time token comparison:** WS `auth` and HTTP bearer/X-Web-Token
  checks now use `subtle::ConstantTimeEq` instead of `==` (new direct
  dependency `subtle 2.6.1`).
- **Redactor hardened:** `is_secret_key` now also matches bare `key` and
  `credential` fragments, so hyphenated forms like `api-key` are redacted
  (over-redaction of e.g. "monkey" accepted as harmless).
- **Tool-pair orphans (task 179 follow-up):** `cap_history` now drops leading
  `tool`-role messages left without their assistant `tool_call` after the
  drain.
- **Panic-proof test cleanup:** `file_tools` traversal tests use a scope
  guard so probe files/symlinks are removed even when an assertion panics.

### Security — Code-review fixes (H9–H13, 2026-10-03)

**Web server hardening (tasks 183, 184):**
- `src/io/web_server/mod.rs`:
  - Server now binds `127.0.0.1` by default (new `[web] bind` option; was hardcoded `0.0.0.0`).
  - Removed `CorsLayer::permissive()` — the UI is served same-origin, so cross-origin access was pure attack surface.
  - New optional shared web auth token (`[web] auth_token`, or `HELIX_WEB_TOKEN` env var which overrides). When set:
    - WS clients must send `{"type":"auth","token":"..."}` before `config_save`/`manifest_save` are accepted (else rejected with an error status); the full config is pushed only after successful auth.
    - HTTP `POST /logs/chat/clear`, `/logs/error/clear`, `/okf/reload`, `/okf/reload/force`, `/okf/manifest` require `Authorization: Bearer <token>` or `X-Web-Token` (401 otherwise).
  - `/okf/webhook` intentionally left open (server-to-server; needs a shared webhook secret to gate — follow-up).
  - Loud startup warnings when no token is set, and when bound to a non-loopback address without a token.
  - WS clients now receive a *redacted* config rendering (secret-looking keys masked as `***REDACTED***`, line-based so comments/formatting survive); `config_save` restores untouched placeholders from the on-disk config before validating/writing and refuses the save if any placeholder survives unmatched.

**Path traversal (task 185):**
- `src/tools/file_tools.rs`: new `resolve_inside()` (canonicalize + prefix check). `read_log` is now constrained under `<cwd>/logs` (defeats `logs/../../config.toml` and symlink escapes); `repo_read`/`repo_grep` constrained to the repo root (defeats `../../.ssh/id_rsa`, absolute-path and symlink escapes). `repo_grep` verified as a no-FS-access placeholder — nothing to constrain. Note: `scan_directory` still accepts absolute paths (same bug class, out of scope — recommend a follow-up task).

### Performance — Code-review fixes (H1–H4, 2026-10-03)

- **H1 (task 177):** `src/io/ollama/mod.rs` — single process-wide `reqwest::Client` via `OnceLock` (`shared_client()`); health checks, model checks, and chat turns now share one connection pool instead of paying fresh TCP handshakes per request.
- **H2 (task 178):** health + model checks collapsed into one cached `/api/tags` probe (60s TTL, keyed by base URL); the 2–3 sequential round trips per turn are now one amortized request. Cache is invalidated when the retry loop exhausts so the next turn re-validates after a real failure.
- **H3 (task 179):** `call_ollama_tools` now enforces a sliding-window history cap (original user prompt + 20 most recent messages) and truncates each tool result to 8,000 chars (char-boundary safe) before feeding it back to the model — per-turn token burn is bounded.
- **H4 (task 180):** static Ollama tool schemas (~25 `json!` literals) built once via `OnceLock` in `src/tools/mod.rs`; `tool_definitions()` clones the cached vec and merges dynamic OKF defs on top per call.

### Fixed — Code-review correctness (H14, 2026-10-03)

- **H14 (task 186.3):** byte-slice panics on non-char-boundaries fixed via new `crate::utils::truncate_str`/`tail_str` helpers: Ollama `result_preview`, web-server chat previews, `read_log` tail truncation, and the same bug class in `src/main.rs` log previews.

### Deferred

- **Tasks 181, 182, 186.1, 186.2, 186.4 (MCP):** `src/mcp_client/` does not exist in this checkout (it arrived in merge `7751f3d`, ahead of `origin/PreRelese`). Findings were verified against `7751f3d` via `git show`; precise fixes are written into each task's details in `.zed/task_list.json`. Apply after pulling `origin/PreRelese`.

### Added — ReasoningEngine Integration (B1–B14)

**Author:** AI Assistant — triggered by user "Cobble"

Completed full integration of the `ReasoningEngine` into the `Cpu<L>`.

#### New Reasoning Features

- **Core reasoning loop** (`run_reasoning_cycle`): hypothesis → plan → execute with self-correction.
- **Lifecycle control**: `start_reasoning`, `stop_reasoning`, `reset_reasoning`, `change_goal`.
- **Observability**:
  - `reasoning_metrics()` — goal, phase, hypothesis count, plan steps, correction cycles.
  - `reasoning_health_check()` — progress detection.
  - `reasoning_status()` — combined paused + metrics + health snapshot.
  - `reasoning_summary()` and `reasoning_trace()` for debug/UI.
- **Pause/Resume**: `pause_reasoning()`, `resume_reasoning()`, `is_reasoning_paused()`.
- **Manual trigger**: `force_next_reasoning_step()`.
- **Bus integration**:
  - Periodic publishing of `reasoning_metrics` every 40 ticks.
  - `reasoning_command` messages (`pause`/`resume`/`reset`/`force_step`).
- **Self-healing**: Reasoning health is now checked inside `self_repair()` with optional auto-reset.
- **Heartbeat integration**: Auto-starts reasoning engine; runs cycles every 20 ticks (respecting pause flag).

#### Files Changed

- `src/cpu/mod.rs` — Added all reasoning control + observation methods.
- `src/cpu/state.rs` — Added `reasoning_paused` flag to `AgentState`.
- `src/reasoning/engine.rs` — Core engine (already present).

#### Documentation

- Added Reasoning API summary comment block in `cpu/mod.rs`.
- Updated `CHANGELOG.md`, `readme.md`, and `flow_map.md`.

**Result**: The agent now has a first-class, observable, controllable reasoning layer that can be driven from the bus or internally via heartbeat.

---

## [Unreleased]

### Audit — Code vs Task List Verification for Tasks 1–59 (2026-04-24)

**Author:** AI Assistant (Claude Sonnet 4.6) — triggered by user "Cobble"

Every task 1–59 was cross-checked against actual source code in `src/`. Task
statuses in `task_list.json` were corrected where the code did not match the
claimed status.

#### Status corrections applied to `task_list.json`

| Task | Title                      | Was       | Now           | Reason                                             |
| ---- | -------------------------- | --------- | ------------- | -------------------------------------------------- |
| 2    | Vector Memory Search       | `done`    | `in_progress` | `dummy_embed()` placeholder — no real embeddings   |
| 3    | Docker & Systemd Deploy    | `done`    | `pending`     | No `Dockerfile` or `.service` file exists          |
| 4    | Web Auth & Polish          | `done`    | `pending`     | Zero JWT / auth code in web server                 |
| 5    | Planning Loop              | `done`    | `in_progress` | Executor stubs only — no real planning logic       |
| 7    | Logging instructions.rs    | `done`    | `in_progress` | Only 1 log call found; rest are comments           |
| 16   | Node-level Mutations       | `done`    | `in_progress` | `replace_node()` function absent                   |
| 31   | Workflow Execution in CPU  | `pending` | `done`        | Fully implemented in `cpu/` + `integration.rs`     |
| 47   | Memory-Aware Prompting     | `done`    | `in_progress` | Subtasks 47.2 (vector) & 47.3 (episodic) not wired |
| 54   | Agent Personality Profiles | `done`    | `in_progress` | Single hardcoded `"neutral"` string, no profiles   |

#### Final tally for tasks 1–59

| Verdict        | Count | IDs                                                                                                              |
| -------------- | ----- | ---------------------------------------------------------------------------------------------------------------- |
| ✅ done        | 39    | 1,6,8,9,10,11,12,13,14,15,17,18,19,20,21,22,23,24,25,26,27,31,41,42,43,44,45,46,48,49,50,51,52,53,55,56,57,58,59 |
| ⚠️ in_progress | 6     | 2, 5, 7, 16, 47, 54                                                                                              |
| ❌ pending     | 13    | 3, 4, 28, 29, 30, 32, 33, 34, 35, 36, 37, 38, 39                                                                 |
| ⏸️ deferred    | 1     | 40                                                                                                               |

Full detail report saved to `Doc's/AiSummary/task_audit_1_59.md`.

---

### Fixed — `.zed/task_list.json` Full Renumber from ID 1 (2026-04-24)

**Author:** AI Assistant (Claude Sonnet 4.6) — triggered by user "Cobble"

#### Problem

The task list started at ID 31 (tasks 1–30 were from a prior phase and had
been removed). This caused Grok-CLI to miscalculate task positions when
navigating by sequential index, producing the wrong task for a given ID.

#### Changes Made

All 75 tasks were renumbered sequentially starting at **ID 1**. Every
reference throughout the file was updated accordingly:

- **75 top-level task `id` fields** renumbered (old 31–105 → new 1–75)
- **All top-level `dependencies` arrays** remapped to new IDs
  - 12 external dependency references to old tasks 1–30 (not in the file,
    all already `"done"`) were dropped cleanly
- **222 subtask `id` strings** remapped (e.g. `"90.1"` → `"60.1"`)
- **28 subtask `dependencies` groups** remapped

#### Key ID mapping (notable tasks)

| Old ID | New ID | Task Title                                         |
| ------ | ------ | -------------------------------------------------- |
| 31     | 1      | LLM Tool Calling (Ollama Functions)                |
| 70     | 40     | Reserved / Removed Task (stub)                     |
| 85     | 55     | Self-Repair Routines                               |
| 90     | 60     | Design Reasoning Protocol Layer (RPL) Architecture |
| 105    | 75     | End-to-End Reasoning Engine CPU Integration Tests  |

#### Result

- JSON validates cleanly — zero parse errors
- IDs 1–75, perfectly sequential, no gaps
- All subtask IDs and dependency references consistent and correct

---

### Fixed — `.zed/task_list.json` Audit and Structural Repair (2026-04-24)

**Author:** AI Assistant (Claude Sonnet 4.6) — triggered by user "Cobble"

#### Problem

Grok-CLI was confusing task IDs when navigating the task list. Asking for
"task 90" would execute a different task, and searching by title
`"Design Reasoning Protocol Layer (RPL) Architecture"` returned the wrong
task number (85 instead of 90).

#### Root Causes Found and Fixed

1. **10 wrong subtask dependency IDs in tasks 90–96** (critical)
   All subtask-level `dependencies` fields inside tasks 90 through 96 were
   offset by exactly 54, pointing to completely unrelated tasks:
   - `task 90.2` had `"dependencies": [36.1]` → fixed to `[90.1]`
   - `task 90.3` had `"dependencies": [36.2]` → fixed to `[90.2]`
   - `task 91.2` had `"dependencies": [37.1]` → fixed to `[91.1]`
   - `task 91.3` had `"dependencies": [37.2]` → fixed to `[91.2]`
   - `task 92.2` had `"dependencies": [38.1]` → fixed to `[92.1]`
   - `task 92.3` had `"dependencies": [38.2]` → fixed to `[92.2]`
   - `task 93.2` had `"dependencies": [39.1]` → fixed to `[93.1]`
   - `task 94.2` had `"dependencies": [40.1]` → fixed to `[94.1]`
   - `task 95.2` had `"dependencies": [41.1]` → fixed to `[95.1]`
   - `task 96.2` had `"dependencies": [42.1]` → fixed to `[96.1]`

2. **Inconsistent subtask ID types** (structural)
   Subtask IDs were a mix of JSON numbers (`31.1`, `90.2`) and strings
   (`"42.10"`, `"87.11"`). JSON numbers cannot distinguish `42.10` from
   `42.1` (they are equal as floats), making `.10+` subtasks unreliable.
   All 215 subtask IDs and 28 subtask dependency references were normalised
   to strings consistently.

3. **Missing task ID 70** (gap in sequence)
   Task 70 was absent, creating a gap between task 69 and task 71. A
   `"deferred"` stub entry was inserted to maintain sequential numbering
   and prevent any array-position-based tool from miscounting tasks.

#### Result

- JSON validates cleanly with no parse errors
- 75 tasks, IDs 31–105, no gaps
- All subtask IDs are strings
- All subtask dependencies reference the correct parent task

---

## [0.6.0] - 2026-05-14

### Added — Ollama Model Preload and Keep-Alive (Task #89)

**Author:** AI Assistant (Claude Sonnet 4.6) — triggered by user "Cobble"

#### New `src/io/ollama/keepalive.rs` module

Standalone keepalive module added to the Ollama IO sub-system:

- **`preload_model(base_url, model)`** — async fn that sends a dummy
  `POST /api/generate` (empty prompt, `num_predict: 0`, `stream: false`) at Helix
  startup to force Ollama to load the model into GPU/CPU memory before the first
  real user query, eliminating cold-start latency.

- **`spawn_keepalive_task(base_url, model, interval_secs)`** — spawns a
  long-lived background Tokio task that fires a heartbeat `POST /api/generate`
  (with `keep_alive: "1h"`) every N seconds (default: 240 s, below Ollama's
  default 5-minute eviction timeout). The task never panics.

- **`read_preload_flag()`** / **`read_keep_alive_secs()`** — env-var config
  helpers with safe defaults.

- **Network resilience (Starlink policy)**: every HTTP call is wrapped in
  `tokio::time::timeout` and retried up to 3 times with exponential-backoff
  delays (2 s → 4 s → 8 s, capped at 30 s). Failures are warnings only —
  Helix never crashes on keepalive errors.

- **10 unit tests** covering config-flag defaults, custom values, garbage input
  fallback, unreachable-host resilience, and zero-interval noop.

#### `src/main.rs` updated

- Fixed duplicate `log`/`tracing` import (compilation error).
- Added `preload_model()` call at startup, guarded by `OLLAMA_PRELOAD` env flag.
- Added `spawn_keepalive_task()` call to start the background heartbeat.
- Reads `OLLAMA_URL`, `OLLAMA_MODEL`, `OLLAMA_PRELOAD`, `OLLAMA_KEEP_ALIVE_SECS`
  from `.env`.

#### `Cargo.toml` updated

- Added `reqwest = { version = "0.11", features = ["json"] }`.
- Added `serde_json = "1.0"`.
- Added `"time"` to Tokio features (required for `tokio::time::sleep`).

#### `config.toml` updated

- Added `[ollama_keepalive]` section documenting `preload` and `interval_secs`.
- Added comments for all related `.env` overrides.

---

## [0.5.0] - 2026-04-12

### Added — Tools and Skills System (Task #88)

**Author:** AI Assistant (Claude Sonnet 4.6) — triggered by user "Cobble"

#### New `src/tools/` module — single source of truth

- **`src/tools/mod.rs`** — Central `execute(name, args) -> String` dispatcher
  and `tool_definitions() -> Value` that returns the Ollama-compatible JSON
  schema array. Both the Ollama agentic loop and the CPU `SkillRegistry` now
  delegate here, so adding a tool in one place automatically makes it available
  everywhere.

- **`src/tools/file_tools.rs`** — File-based tools:
  - `read_log(args)` — reads the tail (≤ 2 000 chars) of any `logs/` file;
    path-traversal guard rejects anything outside `logs/`.
  - `write_note(args)` — sanitises the title into a safe filename, creates
    `notes/`, writes `notes/<title>.md`.
  - `read_note(args)` — reads `notes/<title>.md`; on miss lists available notes.
  - `list_notes()` — scans `notes/` for `.md` files, returns sorted bullet list.

- **`src/tools/system_tools.rs`** — System and memory tools:
  - `send_email(args)` — logs intent and appends to `logs/email_outbox.md`;
    marked TODO for `lettre`/webhook SMTP integration.
  - `system_status()` — reports Unix timestamp, sizes of 3 log files, note
    count, and belief count.
  - `list_tools()` — human-readable catalogue of all tools plus slash commands.
  - `get_beliefs()` — reads and pretty-prints `beliefs.json`.
  - `set_belief(args)` — merges one key/value into `beliefs.json` and persists
    it across restarts.

#### Ollama tool-calling wired to shared tools

- `call_ollama_tools` now calls `crate::tools::execute` instead of the old
  hardcoded `execute_tool` match.
- `default_tools()` and `execute_tool()` are now thin wrappers over the shared
  module (kept for backward-compat with tests).
- `call_ollama` wrapper gains a `bus: &Arc<Bus>` parameter so tool executions
  can be published to the bus.
- **Tool-call events** — every time Ollama invokes a tool, a `tool_call` message
  is published to `"web_interface"` with the tool name, args, and a 200-char
  result preview. The web UI renders these with a distinct gold ⚙ style and
  dark-background `<code>` for the args.

#### `SkillRegistry` fully populated

- All 9 tools registered by name; each closure delegates to
  `crate::tools::execute(name, params)` wrapped in `NodeResult::Text(...)`.
- New `pub fn list_names() -> Vec<&str>` method returns a sorted list of all
  registered skill names.

#### Slash commands in the chat UI

Seven slash commands handled directly in `web_server` without hitting an LLM:

| Command          | Action                                           |
| ---------------- | ------------------------------------------------ |
| `/status`        | `system_status` tool                             |
| `/tools`         | `list_tools` tool                                |
| `/notes`         | `list_notes` tool                                |
| `/note <title>`  | `read_note` tool                                 |
| `/beliefs`       | `get_beliefs` tool                               |
| `/set key=value` | `set_belief` tool                                |
| `/log [file]`    | `read_log` tool (defaults to `logs/chat_log.md`) |
| `/help`          | Lists all slash commands                         |

The web client intercepts messages starting with `/` and sends
`{type: "slash_cmd", cmd}` over WebSocket; the server executes the tool
synchronously and publishes the result back to the chat.

#### CPU memory recording

`Cpu::handle_bus_message` now handles four message types:

- `user_input` — records `"user: <prompt>"` in working memory (existing).
- `chat_request` — records web-UI chat messages in working memory.
- `ollama_response` / `llm_output` — records bot replies (up to 500 chars) in
  working memory so the LLM has conversation context.
- `skill_request` — new: executes a named skill synchronously via
  `crate::tools::execute` and publishes the result to `"web_interface"` with
  type `ollama_response` and `"llm": "skill"`.

#### Test results

`cargo test` — **55 passed, 0 failed, 1 ignored** (live Ollama integration test).
13 new tests cover the tools module: security guard, filename sanitisation,
unknown-tool handling, schema shape, and no-panic guarantees for all tools.

---

## [0.4.0] - 2026-04-12

### Fixed — Chat Round-Trip, Live Logs, and Multi-LLM Routing (Task #87)

**Author:** AI Assistant (Claude Sonnet 4.6) — triggered by user "Cobble"

#### Critical Bug Fixes

- **`&msg.data[..50]` PANIC in `web_server` bus forwarder** — The bus→WebSocket
  bridge thread crashed silently whenever any log message payload was shorter than
  50 bytes (e.g. short startup logs). This killed the forwarder permanently,
  stopping ALL log output and ALL Ollama responses from reaching the UI.
  Fixed with `..50.min(msg.data.len())` guard in both `web_server/mod.rs` and
  `main.rs` log publisher.

- **Broken chat routing — messages silently dropped** — The CPU's
  `handle_bus_message` routed `user_input` to bus channel `"ollama_lan"`, but
  `main.rs` only subscribed a listener on `"ollama"`. Every chat message was
  published to a channel with no subscriber and vanished. Fixed by routing chat
  directly from `web_server` to `"ollama_{name}"` (or `"gemini"`), bypassing the
  CPU for web chat entirely.

- **Wrong Ollama prompt — full JSON blob sent to model** — `handle_ollama_message`
  was passing the raw `message.data` string (e.g.
  `{"type":"chat_request","prompt":"hello","correlation_id":123}`) directly as
  the user prompt to Ollama. The model received a JSON blob instead of the actual
  question. Fixed by extracting the `"prompt"` field from the JSON payload with a
  raw-string fallback.

- **Config struct mismatch in `web_server`** — The local `Config` struct in
  `web_server/mod.rs` had `ollama: OllamaConfig` (single struct) while
  `config.toml` uses `[[ollama]]` (TOML array). Any attempt to validate and save
  the config from the UI always failed with a misleading "Invalid TOML syntax"
  error. Fixed by updating the struct to `ollama: Vec<OllamaConfig>` with an added
  `name: String` field.

- **CPU `route_llm_request` used wrong bus channel names** — `LlmTarget::OllamaLan`
  mapped to `"ollama_lan"` and `LlmTarget::OllamaLocal` to `"ollama_local"`.
  Updated to `"ollama_server"` and `"ollama_local3090"` to match the `name` fields
  in `config.toml`.

#### Architecture Changes

- **Per-backend Ollama handlers in `main.rs`** — Replaced the single monolithic
  Ollama subscriber (listening on `"ollama"`) with a loop over `config.ollama`
  that spawns one independent handler per backend. Each handler subscribes to
  `"ollama_{name}"` (e.g. `"ollama_server"`, `"ollama_local3090"`), performs a
  startup health check, and uses the same sync→async bridge pattern for
  non-blocking concurrent dispatch.

- **`backend_name` parameter added to `handle_ollama_message`** — The response
  published to `"web_interface"` now carries `"llm": backend_name` so the UI can
  display which Ollama instance answered.

- **Dedicated Gemini bus subscriber in `main.rs`** — A new `tokio::spawn` block
  subscribes to the `"gemini"` bus channel and dispatches to
  `handle_gemini_bus_message`.

#### New Features

- **LLM selector in the web UI** — A dynamic row of pill-shaped buttons appears
  above the chat input. Buttons are populated at runtime from the `backends`
  WebSocket message sent on every connection. Currently shows:
  - **Ollama server** (maps to `"ollama_server"` bus channel)
  - **Ollama local3090** (maps to `"ollama_local3090"` bus channel)
  - **Gemini** (maps to `"gemini"` bus channel)

  Selecting a button sets `selectedLlm` in JS; every `sendChat()` call includes
  `llm: selectedLlm` in the WebSocket payload so the server routes to the correct
  backend.

- **Full `llm_gemini/mod.rs` rewrite** — Replaced the old synchronous,
  bus-unaware, hardcoded-key implementation with a production-ready async handler:
  - Reads `GEMINI_API_KEY` from environment (via `dotenvy` / `.env` file).
  - Uses `gemini-2.0-flash` model (upgraded from deprecated `gemini-pro`).
  - `reqwest::Client` with 10 s connect timeout and 60 s request timeout.
  - 3-attempt retry loop with **exponential back-off** (2 s → 4 s → 8 s) for
    Starlink / unstable-connection resilience.
  - Publishes responses directly to `"web_interface"` bus channel (and optionally
    `"cpu"` when a `correlation_id` is present).
  - Error and warning states published to the bus so the UI can show progress.

- **`dotenvy` integration** — Added `dotenvy = "0.15.7"` to `Cargo.toml` and
  `dotenvy::dotenv().ok()` at the top of `main()` so all secrets in `.env`
  (including `GEMINI_API_KEY`) are loaded automatically on startup.

- **`AppState.backends_json`** — The web server now parses `config.toml` at
  startup to build a JSON array of available LLM backends and stores it in
  `AppState`. On every new WebSocket connection the server sends a `backends`
  message; the JS client uses this to build the LLM selector buttons dynamically.

- **Dark-theme UI redesign** — Full CSS overhaul of `MAIN_HTML`:
  - Dark navy/teal colour scheme.
  - WebSocket connection status dot (green = connected, red = disconnected).
  - Log entries now include wall-clock timestamps.
  - **Clear** button on the Logs tab.
  - `WS_URL` uses `location.hostname` instead of hardcoded `localhost` so the UI
    works from any host on the LAN.
  - Smooth scroll on new chat messages and log entries.
  - Chat messages show sender class (`you`, `helix`, `error-msg`, `warning-msg`) for
    colour-coded display.

---

## [0.3.0] - 2025 (prior work)

### Added

- `[[ollama]]` array support in `config.toml` — multiple Ollama instances
  (`server` at `192.168.1.149`, `local3090` at `192.168.1.196`).
- `OllamaRouter` struct in `main.rs` for routing LLM requests across backends.
- `HyEvoIntegration` and `HyEvoEngine` for self-evolving behaviour.
- `SystemManifest` loaded from `system_manifest.md` at CPU startup.
- `TimeScheduler` for tick-based heartbeat (1 000 ms interval).
- Agentic tool-calling loop in `ollama/mod.rs` — model can call `read_log` and
  `send_email` tools, results fed back in a multi-turn loop (up to 10 rounds).
- `LlmTarget` enum (`OllamaLan`, `OllamaLocal`, `Gemini`, `Grok`) for CPU-level
  LLM routing via bus.
- `check_ollama_health`, `fetch_available_models`, `check_model_exists` helpers
  with timeout and retry.
- HTTPS web server using `axum-server` + `rcgen` self-signed certificates.
- Live log forwarding via `WebLogger` → mpsc → bus → WebSocket broadcast.
- Config and Manifest tabs with save-to-disk functionality.

### Fixed

- Duplicate `use log::{debug, error}` in `cpu/cpu.rs` (dead file, not compiled).

---

## [0.2.0] - 2025 (prior work)

### Added

- `Bus` message-routing system with sync `mpsc` channels and subscription model.
- `Cpu<L>` generic struct with `handle_bus_message`, `handle_heartbeat`,
  `execute_instruction`, `run_hyevo_cycle`.
- `MemoryManager` (working memory + beliefs + long-term store).
- `SkillRegistry` and `HookRegistry`.
- `BayesianClassifier` in `src/bayesian.rs`.
- Terminal I/O module.
- TLS certificate auto-generation.

---

## [0.1.0] - 2025 (initial)

### Added

- Initial project scaffold: `src/main.rs`, `src/bus/`, `src/cpu/`, `src/io/`,
  `src/memory/`, `src/skills/`, `src/utils.rs`.
- `config.toml` with `[bot]`, `[ollama]`, `[web]`, `[heartbeat]` sections.
- `system_manifest.md` system constitution.
- `.gitignore` excluding `/target/`, `.env`, `.zed/`, `*.pdb`, `Cargo.lock`.
- MIT `LICENSE`.
- `PROJECT_LAYOUT.md` and `flow_map.md` architecture documentation.
