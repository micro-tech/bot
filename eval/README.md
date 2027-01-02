# Helix harness eval lab

Phase B1 (task 505). Measures agent quality per backend/config on a
fixed Rust task set, through the real Helix worker loop, instead of
judging harness changes by feel.

## Run it (manual only — no routine in B1)

From the repo root on a machine whose `config.toml` has the pinned
`[[backends]]` entries:

```
helix eval --profile desktop
helix eval --profile server --repeats 3
```

Options: `--repeats N` (default 3), `--eval-dir DIR` (default
`eval`), `--out DIR` (default `eval-runs/<ms>-<profile>`).

Output per run: `report.md` + `report.json`, one ATIF
`<task>-r<n>-trajectory.json` per repeat (eval fields in `extra`),
and the throwaway task copies. Reports are committed only via a PR
John merges; run artifacts stay local.

## Rules that are load-bearing

- **No silent fallback.** The profile pins one backend; unreachable
  aborts the run as infra, never reroutes to another model.
- **Local-only profiles.** Non-LAN backend URLs are refused. Cloud
  profiles + the $2 budget gate arrive in B2.
- **Infra ≠ fail.** Backend down, timeout, or scorer-cannot-run is
  `infra` and excluded from pass rates.
- **Held-out split.** Tasks marked `held-out` in `tasks.toml`
  report pass/fail only. Never tune prompts/skills against them;
  that is the AGL-SKILL metric-gaming lesson.
- **Eval toolset.** Repo read/grep/glob, scan, shell confined to
  the run root, `fetch_ref`, `skill_lookup`. No mail, mess hall,
  Home Assistant, server updates, spawn, browser, or MCP/OKF tools.
- **Never live self-edit.** The lab reports; Rook proposes; John
  merges. Skill optimization is a later, separately approved phase.
- **Bounded generation (505.6, tightened 505.7).** Profiles carry
  `max_tokens` (default 1024; 4096 still let final-answer rounds
  run 137–144s at ~34 tok/s) and `reasoning_effort` (default
  `none`), sent on
  every model round; Ollama-kind backends map the cap to
  `options.num_predict`. A timed-out round is never retried, each
  round prints wall time + tool names, and eval never spawns MCP
  servers.

## Authoring a task

1. Fixture crate in `eval/tasks/<id>/` (self-contained, no network,
   no dependencies beyond std).
2. Manifest entry in `eval/tasks.toml`: id (lowercase/digits/dash),
   family (`fix-build` / `implement` / `qa`), split, scorer,
   timeout, prompt.
3. Scorers: `cargo-test` (green in the copy), `hidden-tests`
   (tests in `eval/hidden/<id>.rs`, copied in by the scorer, never
   in the fixture), `contains` (expected substrings in the final
   answer, case-insensitive).
4. Fixture tests must be flake-free: no timing, network, or
   filesystem-order asserts. Verify the reference solution passes
   the scorer before proposing the task.
5. Task set changes land by PR John merges (veto included).

B1 ships 10 draft tasks (7 train / 3 held-out). B2 grows to 20
(14/6), adds the refs on/off A/B profile pair and baseline-drift
re-runs.

## Playbook + Reflector (phase C1, task 506)

ACE-style learning loop, eval-only. `eval/playbook.md` holds
structured bullets (stable `pb-NNN` IDs, helpful/harmful counters
in HTML comments, cap 60 bullets / 6000 injected chars). Profiles
set `playbook = "eval/playbook.md"` (injected as system message) or
`playbook = "none"` (`desktop-noplaybook` A/B control). Trajectories
record real per-round steps (tool calls + paired observations).

```
helix eval --profile desktop --repeats 1
helix eval reflect --run eval-runs/<dir> --profile desktop
```

Reflector reads **train-split trajectories only** (held-out never
read, enforced + tested), asks the pinned local backend for at most
2 concrete bullets per failed task (1 per pass) with evidence
quotes, validates/drops malformed or secret-ish bullets, and writes
`reflections.json` + `reflections.md` in the run dir. Unreachable
pinned backend aborts with nothing written — no silent fallback.

## Curator + held-out gate (phase C2, task 507)

```
eval run (train trajectories)
  -> Reflector draft bullets (train only)
  -> Curator deterministic delta merge
       add | dedupe-increment | counter update | prune proposals
  -> held-out gate: candidate vs current, same profile/backend,
       repeats >= 3 per arm
  -> playbook-proposal.md + playbook-delta.md in the run dir
  -> John merges (or kills) via PR; the tool never writes
       eval/playbook.md
```

```
helix eval playbook propose --run eval-runs/<dir> --profile desktop
helix eval playbook propose --run eval-runs/<dir> --reuse-reflections
helix eval playbook propose --run eval-runs/<dir> --held-out-only
helix eval playbook propose --run eval-runs/<dir> --no-gate
```

Curator rules (deterministic Rust, no model judgement):

- **Add** a validated reflection bullet with a fresh `pb-NNN` ID.
  IDs are never reused: the file header carries `id_high_water`,
  so pruning the highest bullet and merging cannot recycle it.
  Held-out or unknown source tasks, secret-ish or non-concrete
  bullets are rejected and listed in the delta.
- **Dedupe**: normalized token-set similarity >= 0.60 against an
  existing bullet merges instead of adding — source merged,
  counter incremented (harmful when the source task failed with
  the bullet present, helpful otherwise).
- **Counters**: pre-existing bullets get one increment per cycle
  from the source run's **train split only** (majority of scored
  source-family train runs: pass majority `h+1`, fail majority
  `x+1`). Attribution is coarse whole-playbook presence, stated
  in the delta; held-out outcomes never tune counters.
- **Prune proposals, never silent**: `x >= 3 and x > h`, section
  overflow (cap 20 per section), or total overflow (60 bullets /
  6000 injected chars, weakest `h-x` then oldest first). Every
  removal is listed in `playbook-delta.md` with its reason and
  reflected only in the candidate file.
- Existing bullet wording is never rewritten — a delta, not a
  regeneration (ACE context-collapse / brevity-bias guard).

Held-out gate (before a proposal is presented as mergeable):

- Candidate vs current playbook, same profile and pinned backend,
  `--gate-repeats N` with N >= 3 (default 3; below that refuses).
  Default arms run the full manifest so train rates can feed the
  gaming flag — that is 2 x tasks x repeats runs (60 at the
  current 10 tasks / repeats 3). `--held-out-only` cuts it to the
  held-out split (18 runs) and the delta states gaming was not
  assessed.
- **Gate: held-out pass rate must not drop.** A drop marks the
  proposal **REJECTED** in the delta and the CLI exits nonzero.
  No scored held-out runs (all infra) is inconclusive and also
  REJECTED — never clean by default. Infra runs are excluded
  from rates and named.
- **Train up + held-out down = metric gaming suspected**
  (AGL-SKILL shape), flagged in the delta and CLI output.
- The gate is weak while held-out is 3 tasks; the delta says so
  until B2 grows it to 6. `--no-gate` writes an **UNGATED**,
  not-mergeable draft. A counter-only delta whose injected text
  is identical to current skips the gate as noise and says why;
  John's PR approval is still required either way.
- Gate arm reports land in `<run>/gate-<ms>/current|candidate/`.
  Landing: copy `playbook-proposal.md` over `eval/playbook.md`
  in a PR John merges. Overriding a REJECTED/UNGATED proposal is
  John's explicit hand decision, recorded in that PR.
- Success metric (spec): desktop train pass rate moves off the
  3/10 baseline over two proposal cycles without held-out drop,
  or phase C is declared not paying and parked. Production
  injection is C3, separate approval.
