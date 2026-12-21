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

## MemDirector policy layer (2026-12-21)

Adapted from the MemDirector paper/video: memory behaviour is an
explicit six-field policy config (`src/memory/policy.rs`) over the
slow/fast store, instead of choices buried in prompts.

| Field | Values | Default |
|---|---|---|
| writing | fact, verbatim, episodic_semantic, summary_only, no_write | fact |
| conflict | replace_one, replace_many, keep_both, prefer_latest | replace_one |
| topic | none, cue_topic, explicit | cue_topic |
| retrieval | lexical, structured, hybrid | hybrid |
| fusion | balanced, lexical_first, structured_first, latest_first | balanced |
| answering | memory_only, prefer_latest, exact_label | prefer_latest |

- **Routing**: deterministic heuristics, not a trained router.
  Temporal wording ("moved", "no longer") routes to
  prefer-latest; quoted/`exact:` queries route to exact-label
  lexical; list/all wording routes to keep-both; very long writes
  route to summary-only. Tool callers may override any field with
  a `policy` object; the chosen policy is echoed in every
  `memory_write`/`memory_read` result so it is visible in the
  transcript. A learned router only after outcome-labelled traces.
- **Conflict validity**: entries carry `scope`, `topic`, and a
  first-class `valid` flag. A newer fact invalidates an older
  same-cue entry only inside the same scope (a work address does
  not invalidate a home address); invalidated entries stay as
  history with `valid=false` and a replacement link.
  `keep_both` covers one-to-many facts, `replace_many` clears
  every same-cue/scope entry at once.
- **Hybrid retrieval**: BM25-style lexical evidence over
  cue+implication+topic fused with structured evidence (cue
  similarity, topic/scope match, slow-layer standing, topic
  expansion) under the fusion weights. Only valid, unexpired
  entries surface. Exact-label answering requires an exact cue.
- Old `curated_memory.json` files load unchanged (new fields
  default: global scope, no topic, valid).

## Mess hall topics and drive (2026-12-21)

The crew had a room but no subject or drive to chat. Each 2h
drop-by slot now seeds one of twelve rotating topics
(work-adjacent and open-up prompts) and each crew member brings a
standing drive (Rook readiness, Vera accuracy, Radar signals,
Sentinel watchfulness, Lance learning, Trace craft). A live
conversation always wins over the seed topic; if the room is
quiet, the drop-by opens with the topic, gives its own take, and
asks the crew a question. Persona mess-hall sections carry the
same drive line (Upgrade persona pulls it into live files).
