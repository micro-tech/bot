# Configuration (`config.toml`) — task 245

Helix is configured via `config.toml` in the runtime directory (default:
the directory Helix is launched from; the R630 runs from `/home/cobble/helix`).

**Conventions used below:**
- **Required** = Helix fails or misbehaves without it.
- **Defaulted** = safe default applies when omitted (shown in `Default` column).
- Every default was verified against the serde structs / parsing code; the
  section list was generated from the shipped `config.toml` so it can't drift.

**Secrets:** `config.toml` is git-tracked with `skip-worktree` on the R630
so pulls never clobber it. File should be mode `0600`. `HELIX_WEB_TOKEN`
env var overrides `[web] auth_token`.

---

## `[helix]`

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `name` | No | `"Helix"` | Agent display name |

## `[[backends]]` (repeatable — one per local backend)

Canonical section name. `[[ollama]]` is a deprecated alias that still
loads: both sections merge (canonical first) and a duplicate `name`
keeps the first entry with a startup warning. Rename `[[ollama]]` to
`[[backends]]` when convenient — a desktop entry speaking llama.cpp
(`kind = "openai"`) no longer sits under an Ollama heading.

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `name` | **Yes** | — | Instance id (`server`, `desktop`); used in backend ids `ollama_<name>` |
| `url` | **Yes** | — | Base URL, e.g. `http://192.168.1.149:11434` |
| `model` | **Yes** | — | Model tag, e.g. `gemma4:e4b` |
| `kind` | No | `"ollama"` | Wire protocol (task 437): `"ollama"` = native API; `"openai"` = OpenAI-compatible (`/v1/chat/completions`, e.g. llama.cpp `llama-server`). Invalid values drop the entry with a startup warning |
| `api_key` | No | — | Bearer key sent with requests; must match llama-server `--api-key`. Never logged |
| `label` | No | kind-derived | Display label for web picker and error messages (tasks 441/447), e.g. `llama.cpp desktop`. Default: `Ollama <name>` for kind ollama, `llama.cpp <name>` for kind openai. Routing id stays `name` |
| `context_limit` | No | `32768` | Context compressor limit for this model, in estimated tokens (task 490). Set it to the model window actually served by this backend; values below `1024` warn and fall back to the default |
| `compress_at` | No | `0.80` | Fraction of `context_limit` at which older history is summarized locally, preserving the system prompt and recent messages verbatim. Must be greater than `0.0` and at most `1.0`; invalid values warn and fall back to `0.80` |

With `kind = "openai"` the keepalive/preload heartbeat is skipped
(llama-server holds its model resident) and health/model probes use
`GET /v1/models`. Entry names are unchanged, so the backend ladder,
web picker, routines and chat-command envelope are unaffected.

## `[gemini]`

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `model` | No | `"gemini-3.6-flash"` | Gemini model. `GEMINI_MODEL` env var overrides. API key from `GEMINI_API_KEY` (`.env`) |
| `context_limit` | No | `32768` | Context compressor limit for the Gemini model, in estimated tokens (task 490). The example config sets `1048576` for a 1M-token model; adjust it to the selected model. Values below `1024` warn and fall back to the default |
| `compress_at` | No | `0.80` | Fraction of `context_limit` at which older history is summarized locally. Must be greater than `0.0` and at most `1.0`; invalid values warn and fall back to `0.80` |

## `[web]`

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `bind` | No | `"127.0.0.1"` | Bind address. `0.0.0.0` only with `auth_token` set |
| `port` | No | `8443` | HTTPS port |
| `auth_token` | No (but set it if bound beyond localhost) | `""` (open) | Token for mutating endpoints; `HELIX_WEB_TOKEN` overrides |
| `tls_enabled` | No | `false` | TLS on/off |
| `cert_path` | No | `"cert.pem"` | TLS cert |
| `key_path` | No | `"key.pem"` | TLS key |

## `[logging]`

All paths must be relative starting with `logs/`.

| Key | Required? | Default |
|-----|-----------|---------|
| `chat_log` | No | `"logs/chat_log.md"` |
| `error_log` | No | `"logs/error_log.md"` |
| `bus_log` | No | `"logs/bus_log.md"` |
| `hartbeat_log` | No | `"logs/hartbeat_log.md"` |

## `[heartbeat]`

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `interval_seconds` | No | `300` | Heartbeat tick interval |

## `[ollama_keepalive]` (task 89)

Keeps the Ollama model warm in GPU memory.

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `preload` | No | `true` | Dummy request at startup to pre-warm |
| `interval_secs` | No | `240` | Heartbeat interval (0 = disable). Env: `OLLAMA_KEEP_ALIVE_SECS` |

## `[reasoning]`

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `enabled` | No | `true` | Reasoning engine on/off |
| `default_goal` | No | `"Improve agent reliability, safety, and self-correction"` | Fallback goal |
| `cycle_interval_ticks` | No | `20` | Reasoning cycle cadence (minutes) |
| `metrics_interval_ticks` | No | `40` | Metrics cadence (minutes) |
| `health_check_interval_ticks` | No | `100` | Health-check cadence (minutes) |
| `backend` | No | `"local_ollama"` | Local backend, simple cycles; local-only, never auto/cloud |
| `hard_backend` | No | same as `backend` | Stronger local backend, hard cycles (adaptive effort) |
| `max_retries` | No | `1` | Retry bound for unparseable model replies (max 3) |
| `context_cap_chars` | No | `4000` | Signal context cap fed to the model |
| `verifier_enabled` | No | `true` | Independent evidence verifier before closing a hypothesis |
| `max_cycles_per_day` | No | `48` | Hard iteration cap per day |
| `max_tokens_per_day` | No | `200000` | Hard estimated-token cost cap per day |
| `max_cycles_total` | No | `0` | Lifetime cycle cap; 0 = mission-finished condition only |

## `[helix.okf]` (task 164)

Helix as its own OKF server.

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `enabled` | No | `false` | Master switch |
| `server_url` | No | `"http://localhost:8080"` | Self-fetch URL |
| `auto_reload` | No | `true` | Reload on webhook |
| `index_file` | No | `"okf_index.json"` | Index path |
| `poll_interval_secs` | No | `60` | Poll cadence |
| `request_timeout_secs` | No | `30` | Fetch timeout |
| `trace_file` | No | `"okf_traces.jsonl"` | Trace append target |
| `auth_token` | No | `""` | Optional Bearer <redacted> write endpoints |

## `[mcp]` / `[[mcp.servers]]`

External MCP servers over stdio or streamable HTTP. Disabled unless `[mcp] enabled = true`.

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `[mcp] enabled` | No | `false` | Master switch |
| `name` | **Yes** (per server) | — | Namespace: tools appear as `mcp__<name>__<tool>` |
| `command` | One of `command`/`url` | — | Stdio executable to spawn |
| `args` | No | `[]` | Extra argv |
| `[mcp.servers.env]` | No | — | Extra env vars (e.g. `GOOGLE_CLIENT_ID`) |
| `url` | One of `command`/`url` | — | Streamable-HTTP endpoint, e.g. You.com free search `https://api.you.com/mcp/free` (100/day, no key; queries leave the machine — not for finance/private data) |
| `[mcp.servers.headers]` | No | — | Extra HTTP headers for a `url` server; values never logged |

## `[helix.commander]` (task 215)

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `enabled` | No | `true` | Commander delegation mode. `HELIX_COMMANDER_ENABLED=0/1` overrides |

## `[helix.persona]` (task 233)

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `self_author` | No | `false` | **Opt-in.** Lets sub-agents draft persona updates (land as `.pending`, John approves) |

## `[router]` (tasks 217, 236)

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `daily_api_cap_usd` | No | `5.00` | Daily paid-API spend cap (metered tokens, task 236) |
| `cap_block_on_exceed` | No | `false` | `true` = block paid calls over cap; `false` = warn + continue (default; John's call to flip) |

## `[shell]`

Local shell tool (`run_shell`). **Disabled by default**; explicit opt-in.

| Key | Required? | Default | Description |
|-----|-----------|---------|-------------|
| `enabled` | No | `false` | Master switch |
| `default_timeout_secs` | No | `60` | Per-command timeout (1–3600) |
| `workdir` | No | `"."` | Base dir for commands |
| `allow_absolute_paths` | No | `false` | When false, paths must stay under `workdir` |
| `max_output_bytes` | No | `32768` | Per-stream capture cap |

---

## Minimal working example

```toml
[helix]
name = "Helix"

[[backends]]
name = "server"
url = "http://192.168.1.149:11434"
model = "llama3.2:1b"
context_limit = 32768
compress_at = 0.80

[gemini]
model = "gemini-3.6-flash"
context_limit = 1048576
compress_at = 0.80

[web]
bind = "127.0.0.1"
port = 8443
auth_token = "set-me"

[logging]
chat_log = "logs/chat_log.md"
error_log = "logs/error_log.md"
bus_log = "logs/bus_log.md"
hartbeat_log = "logs/hartbeat_log.md"
```

## Reference-based tool results `[tool_refs]` (task 503)

On model loops, oversized results from payload-heavy tools (`read_log`,
`repo_read`, `repo_grep`, `display_file`, `run_shell`, `mess_hall_read`)
are stored once and the model receives a `[tool-ref ...]` envelope:
ref id, byte/line counts, and a bounded head/tail preview. The model
reads exact slices with `fetch_ref` (head/tail/lines/grep/bytes, all
capped). Small results pass through unchanged; slash commands and
other non-model callers always get raw results. Refs are ephemeral and
session-scoped; payloads over 1 MiB spill to `<runtime>/tool-refs/`
(0600) and are swept at startup. `display_file` payloads are
local-only: they never preview or fetch on a cloud backend, and
previews left in history are redacted before a Gemini turn.

```toml
[tool_refs]
enabled = true        # default true
inline_chars = 4000   # results over this become refs (clamped 500..=64000)
```
