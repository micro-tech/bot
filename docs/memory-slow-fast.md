# Slow/fast curated memory

Hard-coded in Helix (`src/memory/curated.rs`), no MCP/A2A server and
no extra LLM. Adapted from the fast-weight external memory (FWEM)
idea: keep the architecture discipline, skip literal weight-space
storage so memory stays inspectable JSON John can read or delete.

## Layers

- **Slow** — standing knowledge: identity, standing orders, durable
  lessons. No expiry. Entries arrive only by `memory_promote` from
  fast, never by a casual write.
- **Fast** — episodic facts and decisions. Default TTL 30 days
  (`ttl_days`, 0 = no expiry); expired entries stop surfacing.

## Entries: cue -> implication

Each entry is a cue (trigger/context that should retrieve it) and an
implication (fact, lesson, or action it contributes), with author,
timestamp, expiry, and supersede links. History is kept: a replaced
entry is marked `superseded_by`, not deleted.

## Curator writer

`memory_write` is state-aware. Before storing it checks live memory:

- exact cue + implication already stored -> duplicate, no write;
- same cue, new implication -> new entry supersedes the old one;
- similar cues -> inserted, and the related entries are reported
  back to the writer so contradictions surface.

Agents should write the delta, not dump transcripts, and
`memory_read` before writing when unsure. Reads rank cue match
first, slow above fast at equal score.

## Storage

`curated_memory.json` beside `beliefs.json` (override with
`HELIX_CURATED_MEMORY_FILE`), rewritten atomically per mutation,
gitignored as runtime state. Existing notes/beliefs/episodes are
untouched; this is the curated layer on top, not a replacement.

## Later, if earned

MCP/A2A exposure, embedding-ranked recall, or an offline learned
ranker only after the plain version proves itself in drills:
reconstruction (what happened), continuation (what next), and
stale-fact supersede checks.
