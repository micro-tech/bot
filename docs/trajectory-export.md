# ATIF trajectory export

Helix can export a `trajectory.json` in the Agent Trajectory
Interchange Format, `ATIF-v1.8` (Harbor RFC 0001): agent name,
version, model, and tool definitions; sequential system/user/agent
steps starting at `step_id` 1; tool calls paired with observations by
`tool_call_id` / `source_call_id`; session and trajectory ids;
`final_metrics` token/cost/step totals (the summed LLM call count
rides in `final_metrics.extra.llm_call_count`, because ATIF has no
root field for it and validators reject undeclared fields); embedded
`subagent_trajectories`; and custom metadata under `extra`.

## Usage

```sh
helix export-trajectory              # writes <runtime_dir>/trajectory.json
helix export-trajectory out.json     # explicit path
HELIX_TRAJECTORY_MODEL=<model> helix export-trajectory
```

Export is an explicit operator action only. Nothing hooks chat
turns, tool dispatch, or the runtime loop, so the hot path pays
nothing. Collection, serialization, and file I/O run inside
`tokio::task::spawn_blocking`; the write is atomic (temp file,
flush, rename), so a crash mid-export never leaves a torn file.

## Sources and honesty limits

- **Chat history** turns become user/agent step pairs. No timestamps
  or per-turn token usage are persisted for chat turns, so none are
  invented; `llm_call_count` is left unset (not tracked) and
  `final_metrics.extra.llm_call_count_complete` reports coverage.
- **Exec log** records become metadata steps in recorded order. The
  exec log is metadata-only by policy, so tool `arguments` carry
  `arg_keys` only and observations carry outcome, duration, and
  result byte counts — never arg values or result bodies. Dangling
  tool calls (start with no finish) are marked, not dropped.
- **Sub-agent registry** records become embedded
  `subagent_trajectories` (task summary + lifecycle status, which is
  all the registry persists), referenced from the spawn step. A
  spawn whose registry record was pruned gets a synthesized stub so
  the reference still resolves.
- **Runtime trace** (`steps_from_runtime_trace`) is the rich
  in-memory form for callers that have one: real prompts, responses,
  tool arguments, and results.

Chat turns carry no timestamps to interleave against exec-log
steps, so a snapshot lists chat turns first, then exec-log steps;
the caveat is stated in the trajectory `notes` field.

## Determinism

Same inputs, same bytes: registry records and tool definitions are
sorted, step ids renumbered sequentially, `extra` maps are
`BTreeMap`s, and object keys are canonicalized recursively before
pretty-printing. Fresh session/trajectory UUIDs are generated only
by snapshot export when the caller supplies no stable ids.

## Code

- `src/trajectory.rs` — ATIF types, builders, validator, atomic
  writer, async export entry points, tests.
