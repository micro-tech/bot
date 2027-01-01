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
`reflections.json` + `reflections.md` in the run dir. Draft only:
Curator delta-merge + held-out gate are phase C2; landing a playbook
version is a PR John merges. Unreachable pinned backend aborts with
nothing written — no silent fallback.
