//! Ollama Handler — bus-integrated, with health check, timeout, and retry.
//!
//! # Responsibilities
//! - Verify Ollama is reachable before sending a request  (`check_ollama_health`)
//! - Call `/api/chat` with a configured timeout and automatic retry
//! - Publish the LLM response **back onto the Bus** so other components can act on it
//! - Publish structured error messages to `"web_interface"` when things go wrong
//!
//! # Starlink note
//! The connection can drop at any moment.  Every outbound HTTP request goes
//! through a retry loop with exponential-ish back-off, and every `reqwest`
//! client is built with explicit connect + total-request timeouts so nothing
//! ever hangs silently.

#![allow(dead_code)]

use log::{debug, error};
use log::{info, warn};
use reqwest::Client;
use serde_json::Value;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use crate::bus::Bus;
use crate::bus::Message;
use crate::utils::log_to_file;
use crate::utils::now_ms;
use serde_json::json;

// OllamaLlm trait (step 1)
pub mod llm_trait;

// OllamaLlm implementation (step 2)
pub mod llm_impl;

// Ollama model preload + keep-alive heartbeat (task 89). Declared here so
// startup can warm each backend and keep its model resident; without this
// the model is evicted 5 min after idle and the next turn pays a cold
// load (gpt-oss-20b measured 53.6 s to load on the .149 box, 2026-11-11).
pub mod keepalive;

// ── OllamaRouter ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct OllamaBackend {
    pub url: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct OllamaRouter {
    backends: Vec<OllamaBackend>,
}

impl OllamaRouter {
    pub fn new() -> Self {
        Self { backends: vec![] }
    }

    pub fn add_backend(&mut self, url: String, model: String) {
        self.backends.push(OllamaBackend { url, model });
    }

    pub fn default(&self) -> Option<&OllamaBackend> {
        self.backends.first()
    }
}

impl Default for OllamaRouter {
    fn default() -> Self {
        Self::new()
    }
}

// ── tunables ──────────────────────────────────────────────────────────────────

/// Seconds to wait for the TCP connection to be established.
const CONNECT_TIMEOUT_SECS: u64 = 5;

/// Maximum seconds to wait for the full HTTP response once connected.
///
/// 300 s, not 90 s: the .149 box has no GPU, so a cold model load alone
/// takes ~54 s (gpt-oss-20b measured 2026-11-11: 53.6 s load, 62.5 s total
/// for a two-word reply), and a real turn adds prompt eval plus generation
/// on top of the load. 90 s was tight enough that a cold first turn could
/// die mid-load. This is a ceiling, not a delay — a warm call still
/// returns in seconds. The health probe uses its own short-timeout client
/// (see [`probe_client`]) so a wedged server can't stall a turn here.
const REQUEST_TIMEOUT_SECS: u64 = 300;

/// How long Ollama is asked to keep a model resident after a request
/// (`keep_alive` field on `/api/chat` and `/api/generate`). Ollama evicts
/// an idle model after 5 min by default; asking for 1 h on every turn
/// means active use alone keeps the model warm even if the keepalive
/// heartbeat task is ever disabled or dies.
pub(crate) const OLLAMA_KEEP_ALIVE: &str = "1h";

/// Retry policy now lives in the shared helper (`crate::io::retry`):
/// up to 5 attempts, jittered exponential backoff 2 s -> 60 s cap.
/// (The old per-handler MAX_RETRIES / RETRY_DELAY_MS are gone with the
/// outer retry loop — see H4, task 373.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LlmTarget {
    OllamaLan,   // your server Ollama
    OllamaLocal, // your 3090 box
    Gemini,
    Grok,
}

// ── client factory ────────────────────────────────────────────────────────────

/// Build a `reqwest::Client` with connection and request timeouts pre-set.
/// Called once to seed the shared client (see [`shared_client`]).
fn build_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .expect("Failed to build reqwest HTTP client")
}

/// Process-wide shared `reqwest::Client`, built once from [`build_client`].
/// `Client::clone()` is cheap (Arc-backed connection pool), so every health
/// check, model check, and chat turn reuses the same pool — keep-alive works
/// and per-turn TCP handshakes are gone.
static SHARED_CLIENT: OnceLock<Client> = OnceLock::new();

/// Return the shared HTTP client, building it once on first use.
pub fn shared_client() -> Client {
    SHARED_CLIENT.get_or_init(build_client).clone()
}

/// A short-timeout client for the `/api/tags` health/model probes only.
/// The chat client allows up to [`REQUEST_TIMEOUT_SECS`] (300 s) so a cold
/// model load can finish, but a probe must fail fast: it runs on the
/// critical path of every chat turn (60 s cache), and a wedged server
/// must not stall a turn for minutes before the real request is attempted.
fn probe_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(10))
        .build()
        .expect("Failed to build reqwest probe HTTP client")
}

/// Install the rustls ring crypto provider for tests.
///
/// The binary does this in `main()`; the lib test harness does not, and
/// reqwest is built with `rustls-tls-manual-roots-no-provider`, so any test
/// that builds a `reqwest::Client` must call this first.
#[cfg(test)]
pub(crate) fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

// ── health/model probe cache (task 178) ───────────────────────────────────────
// Every chat turn used to cost 2–3 sequential `/api/tags` round trips (health
// check, model-existence check, and a re-fetch on failure) before the real
// work started. One `/api/tags` response carries everything needed for both
// checks, so we probe once and trust the result for PROBE_TTL. The entry is
// invalidated when a real request fails, forcing re-validation on next turn.

/// How long a `/api/tags` probe result is trusted before re-checking.
const PROBE_TTL: Duration = Duration::from_secs(60);

/// Cached outcome of one `/api/tags` probe.
#[derive(Debug, Clone)]
enum OllamaProbe {
    /// Reachable; carries the installed model list.
    Healthy(Vec<String>),
    /// Connection refused / timed out / non-2xx.
    Unreachable,
    /// Probe inconclusive (DNS, parse error…): caller may proceed anyway.
    Unknown(String),
}

static PROBE_CACHE: OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (OllamaProbe, std::time::Instant)>>,
> = OnceLock::new();

fn probe_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<String, (OllamaProbe, std::time::Instant)>> {
    PROBE_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Health + model list for `base_url`, served from a 60s TTL cache.
/// One `/api/tags` round trip populates both — no separate health check needed.
async fn probe_ollama(base_url: &str) -> OllamaProbe {
    if let Ok(cache) = probe_cache().lock()
        && let Some((probe, at)) = cache.get(base_url)
        && at.elapsed() < PROBE_TTL
    {
        return probe.clone();
    }
    let probe = probe_ollama_fresh(base_url).await;
    if let Ok(mut cache) = probe_cache().lock() {
        cache.insert(
            base_url.to_string(),
            (probe.clone(), std::time::Instant::now()),
        );
    }
    probe
}

/// Single fresh `/api/tags` probe (no cache).
async fn probe_ollama_fresh(base_url: &str) -> OllamaProbe {
    // Short-timeout probe client: a health check must fail fast, never
    // wait out the 300 s chat budget (see [`probe_client`]).
    let client = probe_client();
    let url = format!("{}/api/tags", base_url);
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() || e.is_connect() => return OllamaProbe::Unreachable,
        Err(e) => return OllamaProbe::Unknown(e.to_string()),
    };
    if !resp.status().is_success() {
        return OllamaProbe::Unreachable;
    }
    match resp.json::<Value>().await {
        Ok(json) => {
            let models = json["models"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m["name"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            OllamaProbe::Healthy(models)
        }
        Err(e) => OllamaProbe::Unknown(format!("failed to parse /api/tags JSON: {e}")),
    }
}

/// True when an Ollama box at `base_url` looks usable right now.
/// Served from the 60s probe cache (no extra round trip in the common case).
/// `Unknown` counts as usable — the caller may proceed anyway; only a hard
/// `Unreachable` (refused/timeout/non-2xx) counts as down.
pub async fn ollama_reachable(base_url: &str) -> bool {
    !matches!(probe_ollama(base_url).await, OllamaProbe::Unreachable)
}

/// Drop the cached probe for `base_url` so the next turn re-validates.
/// Called when a real request fails — the cache must not mask an outage.
pub fn invalidate_ollama_probe(base_url: &str) {
    if let Ok(mut cache) = probe_cache().lock() {
        cache.remove(base_url);
    }
}

/// Does `model` match an entry of the installed-model list?
/// (Exact match, or base-name match: `"llama3.2"` matches `"llama3.2:latest"`.)
fn model_in_list(models: &[String], model: &str) -> bool {
    let model_base = model.split(':').next().unwrap_or(model);
    models
        .iter()
        .any(|a| a == model || a.split(':').next().unwrap_or(a) == model_base)
}

// ── health check ──────────────────────────────────────────────────────────────

/// Ping `{base_url}/api/tags` to verify that Ollama is alive and responding.
///
/// Returns `true` when the endpoint replies with a 2xx status code.
/// Served from a 60s TTL probe cache (see [`probe_ollama`]): consecutive calls
/// within the window cost no extra round trip. Use [`invalidate_ollama_probe`]
/// to force re-validation after a real request failure.
///
/// # Example
///
/// ```ignore
/// // (async context required)
/// if check_ollama_health("http://localhost:11434").await {
///     println!("Ollama is up!");
/// }
/// ```
pub async fn check_ollama_health(base_url: &str) -> bool {
    match probe_ollama(base_url).await {
        OllamaProbe::Healthy(_) => {
            info!("Ollama health-check ✅  ({}/api/tags reachable)", base_url);
            true
        }
        OllamaProbe::Unreachable => {
            error!("Ollama health-check ❌  unreachable: {}", base_url);
            false
        }
        OllamaProbe::Unknown(e) => {
            warn!("Ollama health-check ⚠️  inconclusive: {}", e);
            false
        }
    }
}

// ── model discovery ───────────────────────────────────────────────────────────

/// Query `/api/tags` and return the list of locally-pulled model names.
///
/// Useful for startup diagnostics and for generating a helpful error message
/// when the configured model is not found.
pub async fn fetch_available_models(base_url: &str) -> Result<Vec<String>, String> {
    // Short-timeout probe client (see [`probe_client`]).
    let client = probe_client();
    let url = format!("{}/api/tags", base_url);

    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Failed to reach Ollama /api/tags: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Ollama /api/tags returned HTTP {}", resp.status()));
    }

    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse /api/tags JSON: {}", e))?;

    let names = json["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m["name"].as_str().map(String::from))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(names)
}

/// Return `true` if `model` is present in Ollama's local model list.
///
/// Matching rules (in order):
/// 1. Exact name match:  `"qwen3.5:4b"` == `"qwen3.5:4b"`
/// 2. Base-name match:   `"llama3.2"` matches `"llama3.2:latest"`
///
/// Returns `Err` only if the `/api/tags` request itself fails.
pub async fn check_model_exists(base_url: &str, model: &str) -> Result<bool, String> {
    let available = fetch_available_models(base_url).await?;
    let model_base = model.split(':').next().unwrap_or(model);

    let found = available
        .iter()
        .any(|a| a == model || a.split(':').next().unwrap_or(a) == model_base);

    Ok(found)
}

// ── public entry-point ────────────────────────────────────────────────────────

/// Receive a bus `Message`, call Ollama, and publish the response back on the bus.
///
/// Flow:
/// 1. Health-check Ollama — if unreachable, publish an error and return early.
/// 2. Model validation — query `/api/tags`; if the configured model is not
///    installed, publish a clear error listing what IS available and return.
///    This prevents burning the full retry budget on a 404 that will never
///    succeed, and gives the user an actionable fix immediately.
/// 3. Call `/api/chat` once. Transient HTTP failures are retried per-round
///    INSIDE the tool loop (H4, task 373) with the shared backoff (H3);
///    a 404 "model not found" fails fast there. There is no outer retry
///    around the whole loop, so a late failure never replays earlier rounds.
/// 4. On success:
///    - Publish the LLM text to `message.from`  (reply to original sender).
///    - Publish a structured `ollama_response` JSON to `"web_interface"`.
/// 5. On total failure: publish a structured `error` JSON to `"web_interface"`.
///
/// # Parameters
/// * `message`   — The incoming bus message to process.
/// * `bus`       — Shared bus handle used to publish replies.
/// * `base_url`  — Ollama base URL, e.g. `"http://localhost:11434"`.
/// * `model`     — Model name, e.g. `"llama3.2"`.
pub async fn handle_ollama_message(
    message: Message,
    bus: &Arc<Bus>,
    base_url: &str,
    model: &str,
    backend_name: &str,
) -> Option<String> {
    info!(
        "Ollama ← from='{}' data='{}'",
        message.from,
        truncate(&message.data, 120)
    );

    let client = shared_client();

    // ── 1+2. health check + model validation (single cached probe) ────────────
    // One `/api/tags` round trip (amortized over PROBE_TTL) covers both the
    // reachability check and the model-availability check that used to cost
    // 2–3 sequential round trips per turn.
    log::debug!("[ollama_{}] probing {} ...", backend_name, base_url);
    match probe_ollama(base_url).await {
        OllamaProbe::Healthy(models) => {
            log::info!("[ollama_{}] Ollama reachable ✅", backend_name);
            if !model_in_list(&models, model) {
                let list = if models.is_empty() {
                    "  (no models found — run `ollama pull <model>` first)".to_string()
                } else {
                    models
                        .iter()
                        .map(|m| format!("  • {}", m))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let err = format!(
                    "Model '{}' is NOT installed in Ollama.\n\
                     Fix: update config.toml  →  [ollama] model = \"<name>\"\n\
                          or run: ollama pull {}\n\
                         Available models:\n{}",
                    model, model, list
                );
                error!("{}", err);
                publish_error(bus, &err);
                return None;
            }
            info!("Model '{}' is available in Ollama ✅", model);
            log::info!("[ollama_{}] model '{}' exists ✅", backend_name, model);
        }
        OllamaProbe::Unreachable => {
            let err = format!(
                "Ollama is not reachable at '{}'.\n\
                 Common causes:\n\
                 • Ollama not running on that machine\n\
                 • Firewall blocking the port\n\
                 • Ollama bound only to 127.0.0.1 (default). Fix: set OLLAMA_HOST=0.0.0.0 before starting Ollama, or use `ollama serve --host 0.0.0.0`\n\
                 • Wrong IP in config.toml for this backend",
                base_url
            );
            error!("{}", err);
            publish_error(bus, &err);
            return None;
        }
        OllamaProbe::Unknown(e) => {
            // If we can't even check, log a warning and try anyway.
            warn!(
                "Could not verify Ollama health/model availability ({}). Proceeding — may get a 404.",
                e
            );
            log::debug!(
                "[ollama_{}] probe inconclusive ({}), proceeding anyway",
                backend_name,
                e
            );
        }
    }

    // ── 3. single attempt ─────────────────────────────────────────────────────
    // H4 (task 373): no outer retry around the whole tool loop. Transient
    // HTTP failures are retried per-round INSIDE call_ollama (task 373), so
    // a failure in round 3 no longer replays rounds 1-2. Retrying the whole
    // loop here would duplicate tool side effects and re-bill. A failure
    // that escapes the inner retry is final for this turn.

    // Extract the actual prompt text from the JSON payload (if any).
    let prompt: String = serde_json::from_str::<serde_json::Value>(&message.data)
        .ok()
        .and_then(|v| v["prompt"].as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| message.data.clone());

    // Task 238: correlation_id up front — token messages need it.
    let correlation_id: u64 = serde_json::from_str::<serde_json::Value>(&message.data)
        .ok()
        .and_then(|v| v["correlation_id"].as_u64())
        .unwrap_or(0);

    // Task 238: stream tokens to the UI as they arrive. The callback
    // publishes lightweight `llm_token` bus messages; the CPU forwarder
    // turns them into `chat_token` WS messages. The final `llm_response`
    // still carries the complete text (unchanged contract).
    let bus_clone = Arc::clone(bus);
    let backend_tag = format!("ollama_{}", backend_name);
    // Task 238: Arc<dyn Fn> so the callback is Send (spawned task bound).
    // The token callback takes its own clone so `backend_tag` stays available
    // below — it is also passed to `call_ollama` so artifact tool results
    // (task 335) publish with the same backend identity as chat replies.
    let token_tag = backend_tag.clone();
    let on_token: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |token: String| {
        let token_msg = crate::bus::Message {
            to: "cpu".to_string(),
            from: token_tag.clone(),
            data: serde_json::json!({
                "type": "llm_token",
                "correlation_id": correlation_id,
                "token": token,
            })
            .to_string(),
            timestamp: now_ms(),
        };
        let _ = bus_clone.publish(token_msg);
    });

    match call_ollama(
        &client,
        base_url,
        model,
        &prompt,
        bus,
        &backend_tag,
        Some(on_token.clone()),
    )
    .await
    {
        // SUCCESS — Ollama returned a valid response
        Ok(response) => {
            info!("Ollama ✅  replied — {} chars", response.len());

            // Task 223: record the completed turn for conversation history.
            crate::chat_history::record_turn(&prompt, &response);

            // correlation_id was extracted up front (task 238) for token messages.

            // Build the correct CPU-bound message
            let response_msg = Message {
                to: "cpu".to_string(),
                from: format!("ollama_{}", backend_name),
                data: serde_json::json!({
                    "type": "llm_response",
                    "correlation_id": correlation_id,
                    "msg": response,
                })
                .to_string(),
                timestamp: now_ms(),
            };

            // Publish to CPU (single source of truth for responses).
            // Task 265: server diagnostic → log::, not println!.
            info!(
                "[ollama_{}] ✅ SUCCESS from Ollama, publishing llm_response to 'cpu' ({} chars)",
                backend_name,
                response.len()
            );
            if let Err(e) = bus.publish(response_msg.clone()) {
                let error_msg = format!(
                    "Ollama {} failed to publish LLM response: {}",
                    backend_name, e
                );
                log_to_file(&error_msg);
                error!("{}", error_msg);
            } else {
                debug!("Ollama {} published LLM response to CPU", backend_name);
                log_to_file(&format!(
                    "Ollama {} published LLM response to CPU",
                    backend_name
                ));
            }

            // REMOVED: direct publish to web_interface to avoid duplicate replies.
            // The CPU forwarder will handle turning llm_response into llm_output.

            Some(response)
        }

        Err(e) => {
            let last_err = e.to_string();
            warn!("Ollama turn failed: {}", last_err);
            // Task 265: the println! duplicate of the warn! above is
            // gone — one report per failure, through log::.

            // A 404 "model not found" is already failed-fast inside the
            // per-round retry; log the hint so the operator sees the fix.
            if last_err.contains("404")
                || (last_err.to_lowercase().contains("model")
                    && last_err.to_lowercase().contains("not found"))
            {
                error!(
                    "Model '{}' not found in Ollama. \
                     Check config.toml [ollama] model or run `ollama pull {}`.",
                    model, model
                );
            }

            // The server may have gone away: drop the cached probe so the
            // next turn re-validates instead of trusting a stale "healthy".
            invalidate_ollama_probe(base_url);
            let err = format!("Ollama failed: {}", last_err);
            error!("{}", err);
            // Task 223: keep the failed turn so "try again" still resolves against
            // the original request.
            crate::chat_history::record_turn(&prompt, "");
            publish_error(bus, &err);
            None
        }
    }
}

// ── internal HTTP helpers ─────────────────────────────────────────────────────

/// Wrapper that assembles the default tool-list and delegates to the loop.
/// `on_token` (Arc, Send) enables streaming (task 238); `None` = buffered (sub-agents).
/// `backend_from` is the bus identity for this backend (`ollama_server` /
/// `ollama_desktop`); artifact tool results publish under it (task 335).
async fn call_ollama(
    client: &Client,
    base_url: &str,
    model: &str,
    prompt: &str,
    bus: &Arc<Bus>,
    backend_from: &str,
    on_token: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let tool_defs = crate::tools::tool_definitions();
    tools::call_ollama_tools(tools::CallOllamaToolsArgs {
        client,
        base_url,
        model,
        prompt,
        tools: tool_defs,
        bus,
        backend_from,
        on_token,
    })
    .await
}

// ── Task 238: streaming NDJSON support ─────────────────────────────────────

/// Parse one NDJSON line from Ollama's streaming `/api/chat`.
/// Returns `(token_text, is_done)`. Empty lines and unparseable lines yield
/// `None` (skipped). The token is `message.content`; `done: true` marks the
/// final line (which also carries `prompt_eval_count`/`eval_count`).
pub fn parse_stream_line(line: &str) -> Option<(String, bool)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    let token = v
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let done = v.get("done").and_then(|d| d.as_bool()).unwrap_or(false);
    Some((token, done))
}

/// Extract `message.tool_calls` from one NDJSON streaming line, if present.
/// Used by `read_streaming_response` on EVERY line (not just the `done`
/// line): some models emit the tool call in a non-final line, and dropping
/// it made the loop see empty content + no tool calls (task 334).
fn extract_tool_calls(line: &str) -> Option<Value> {
    serde_json::from_str::<Value>(line.trim())
        .ok()?
        .get("message")
        .and_then(|m| m.get("tool_calls"))
        .cloned()
}

/// Consume a streaming `/api/chat` response, invoking `on_token` for each
/// content token as it arrives. Returns the reassembled single `message`
/// object (same shape as the non-streaming response's `message` field) so
/// the tool loop can inspect `tool_calls`.
///
/// The final `done` line's eval counts are merged into the returned object
/// under the top-level keys Ollama uses (`prompt_eval_count`, `eval_count`),
/// keeping task-236 metering working on the streaming path.
async fn read_streaming_response(
    resp: reqwest::Response,
    on_token: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let mut content = String::new();
    let mut tool_calls: Option<Value> = None;
    let mut eval_counts = serde_json::Map::new();
    let mut buf = String::new();
    let on_token = on_token;

    // Pull chunks with resp.chunk() (no `stream` feature needed) and split
    // NDJSON lines incrementally for time-to-first-token.
    let mut resp = resp;
    loop {
        let chunk = resp.chunk().await.map_err(|e| {
            let e: Box<dyn std::error::Error + Send + Sync> =
                format!("stream read error: {}", e).into();
            e
        })?;
        let Some(bytes) = chunk else { break };
        buf.push_str(&String::from_utf8_lossy(&bytes));
        // Process complete lines, keeping any partial tail buffered.
        while let Some(nl) = buf.find('\n') {
            let line: String = buf.drain(..=nl).collect();
            let Some((token, done)) = parse_stream_line(&line) else {
                continue;
            };
            if !token.is_empty() {
                content.push_str(&token);
                if let Some(cb) = on_token.as_ref() {
                    cb(token.clone());
                }
            }
            // Task 334: capture tool_calls from ANY line, not just the
            // final `done` line. Some models (small Gemma quants in
            // particular) emit the tool call in a non-final streaming
            // line; the old code only looked at the done line, so those
            // calls were silently dropped and the loop then saw empty
            // content + no tool calls ("Ollama returned an empty content
            // field"). Later lines overwrite earlier ones, so the final
            // line still wins when it carries the call.
            if let Some(tc) = extract_tool_calls(&line) {
                tool_calls = Some(tc);
            }
            if done {
                // Capture eval counts from the final line.
                if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                    for k in ["prompt_eval_count", "eval_count"] {
                        if let Some(n) = v.get(k) {
                            eval_counts.insert(k.to_string(), n.clone());
                        }
                    }
                }
            }
        }
    }
    // Trailing line without a newline terminator.
    if !buf.trim().is_empty() {
        if let Some((token, _)) = parse_stream_line(&buf)
            && !token.is_empty()
        {
            content.push_str(&token);
            if let Some(cb) = on_token.as_ref() {
                cb(token.clone());
            }
        }
        // Task 334: same as the main loop — a tool call in the trailing
        // partial line must not be dropped.
        if let Some(tc) = extract_tool_calls(&buf) {
            tool_calls = Some(tc);
        }
    }

    let mut message = serde_json::json!({ "role": "assistant", "content": content });
    if let Some(tc) = tool_calls {
        message["tool_calls"] = tc;
    }
    let mut parsed = serde_json::json!({ "message": message });
    for (k, v) in eval_counts {
        parsed[k] = v;
    }
    Ok(parsed)
}

// ── Tools-related code extracted to submod ─────────────────────────────

pub mod tools {
    use super::*; // Import top-level dependencies

    /// Max characters of a single tool result fed back into the model.
    /// Tool output is unbounded (log tails, greps, scans); the model only
    /// needs the head of it. Char-boundary safe via [`truncate`].
    const MAX_TOOL_RESULT_CHARS: usize = 8_000;

    /// Sliding-window cap on the message history sent to Ollama: the original
    /// user prompt (index 0) plus the most recent turns.
    const MAX_HISTORY_MESSAGES: usize = 21;

    /// Drop the oldest middle messages, always keeping the original user
    /// prompt (index 0) and the most recent `MAX_HISTORY_MESSAGES - 1`.
    ///
    /// A drain can land between an assistant message carrying `tool_calls`
    /// and its `tool`-role result, orphaning one side of the pair. After
    /// draining, drop any leading `tool` messages left without their call —
    /// a result with no call is confusing to the model.
    fn cap_history(messages: &mut Vec<Value>) {
        if messages.len() > MAX_HISTORY_MESSAGES {
            let keep = MAX_HISTORY_MESSAGES - 1;
            messages.drain(1..messages.len() - keep);
            while messages
                .get(1)
                .and_then(|m| m.get("role"))
                .and_then(|r| r.as_str())
                == Some("tool")
            {
                messages.remove(1);
            }
        }
    }

    /// Build the `/api/chat` request body.
    ///
    /// `keep_alive` (see [`super::OLLAMA_KEEP_ALIVE`]) asks Ollama to hold
    /// the model resident for an hour after the turn, so active use alone
    /// keeps a backend warm between keepalive heartbeats instead of
    /// letting it be evicted 5 min after idle and cold-loading next turn.
    fn chat_request_json(model: &str, messages: &[Value], tools: &Value, stream: bool) -> Value {
        json!({
            "model": model,
            "messages": messages,
            "tools": tools,
            "stream": stream,
            "keep_alive": super::OLLAMA_KEEP_ALIVE,
        })
    }

    /// Agentic tool-calling loop:
    /// - Send the prompt.
    /// - If the model returns `tool_calls`, execute them locally and send results back.
    /// - Repeat until the model returns plain text content.
    ///
    /// Task 238: when `on_token` is `Some`, the `/api/chat` call streams
    /// (NDJSON) and each content token is pushed to the callback as it
    /// arrives — the caller forwards them to the UI for time-to-first-token.
    /// `None` keeps the legacy buffered behavior (sub-agents need the
    /// complete text before proceeding).
    /// Parse a `✅ Artifact saved: /artifacts/<file> (<kind>, <n> bytes)`
    /// tool result. Returns (url, kind) on success, None otherwise.
    /// The format is owned by `artifact_saved_string` (tools::file_tools)
    /// — keep the two in sync.
    pub fn parse_artifact_saved(result: &str) -> Option<(String, String)> {
        let rest = result.strip_prefix("✅ Artifact saved: ")?;
        let (url, tail) = rest.split_once(" (")?;
        let kind = tail.split(',').next()?.trim();
        if url.is_empty() || kind.is_empty() {
            return None;
        }
        Some((url.to_string(), kind.to_string()))
    }

    /// If `result` is a successful `create_artifact` / `create_network_map`
    /// / `create_full_network_map` outcome, publish a
    /// `{type:"artifact", url, kind, title}` bus message to `web_interface`
    /// so the UI renders the artifact card inline. No-op for any other
    /// tool or result. `from` is the backend tag (`ollama_server` /
    /// `ollama_desktop` / `gemini`) so the bridge can stamp the same
    /// `backend` label as chat replies (PR #54).
    pub fn publish_artifact_if_saved(
        bus: &Arc<Bus>,
        from: &str,
        name: &str,
        args: &Value,
        result: &str,
    ) {
        if name != "create_artifact"
            && name != "create_network_map"
            && name != "create_full_network_map"
        {
            return;
        }
        let Some((url, kind)) = parse_artifact_saved(result) else {
            return;
        };
        let title = args
            .get("title")
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or(if name == "create_network_map" {
                "Network Map"
            } else if name == "create_full_network_map" {
                "Full Network Map"
            } else {
                "Artifact"
            });
        let _ = bus.publish(crate::bus::Message {
            to: "web_interface".to_string(),
            from: from.to_string(),
            data: serde_json::json!({
                "type": "artifact",
                "url": url,
                "kind": kind,
                "title": title,
            })
            .to_string(),
            timestamp: now_ms(),
        });
    }

    /// Bundled arguments for `call_ollama_tools` (task 389).
    pub struct CallOllamaToolsArgs<'a> {
        pub client: &'a Client,
        pub base_url: &'a str,
        pub model: &'a str,
        pub prompt: &'a str,
        pub tools: Value,
        pub bus: &'a Arc<Bus>,
        pub backend_from: &'a str,
        pub on_token: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    }

    pub async fn call_ollama_tools(
        args: CallOllamaToolsArgs<'_>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let CallOllamaToolsArgs {
            client,
            base_url,
            model,
            prompt,
            tools,
            bus,
            backend_from,
            on_token,
        } = args;
        // Task 215: commander system prompt — the model needs to know it
        // should delegate via spawn_subagent instead of chatting.
        let mut messages = Vec::new();
        if let Some(sys) = crate::tools::subagent_tool::commander_system_message() {
            messages.push(sys);
        }
        // Conversation history (task 223): recent turns as proper
        // user/assistant messages so follow-ups ("try again") resolve
        // against prior turns. The in-flight turn is recorded only after
        // its reply is produced, so it can never appear here twice.
        for turn in crate::chat_history::recent_turns() {
            messages.push(json!({"role": "user", "content": turn.user}));
            messages.push(json!({"role": "assistant", "content": turn.assistant}));
        }
        messages.push(json!({"role": "user", "content": prompt}));

        // Guard against infinite tool-call loops (e.g. a badly behaved model)
        let max_tool_rounds = 10usize;
        let mut tool_rounds = 0usize;

        // Task 238: streaming enabled once, outside the loop (avoids
        // borrow-across-iterations issues with the callback).
        let stream = on_token.is_some();

        loop {
            // Sliding-window cap: the history would otherwise grow without
            // bound across tool rounds, re-sending everything every turn.
            cap_history(&mut messages);

            // H4 (task 373): retry THIS round's HTTP call inside the loop,
            // not the loop as a whole. A failure in round 3 used to replay
            // rounds 1-2 (duplicating tool side effects and re-billing);
            // now only the failed HTTP call is retried, with the shared
            // backoff (H3, task 372). 429/503/5xx retry (honouring
            // Retry-After); other 4xx fail fast. The body is only read for
            // a fatal status, so a retryable response is dropped unparsed.
            let request_body = chat_request_json(model, &messages, &tools, stream);
            let policy = crate::io::retry::RetryPolicy::default();
            let client_owned: reqwest::Client = (*client).clone();
            let resp = crate::io::retry::retry_with_backoff(&policy, |attempt| {
                let client = client_owned.clone();
                let url = format!("{}/api/chat", base_url);
                let body = request_body.clone();
                async move {
                    match client.post(url).json(&body).send().await {
                        Err(e) => {
                            let mapped: Box<dyn std::error::Error + Send + Sync> = if e.is_timeout()
                            {
                                format!("request timed out after {}s: {}", REQUEST_TIMEOUT_SECS, e)
                                    .into()
                            } else if e.is_connect() {
                                format!("connection error: {}", e).into()
                            } else {
                                format!("HTTP error: {}", e).into()
                            };
                            if crate::io::retry::is_retryable_reqwest_error(&e) {
                                Err(crate::io::retry::RetryError::Retryable {
                                    source: mapped,
                                    delay: policy.backoff_delay(attempt),
                                })
                            } else {
                                Err(crate::io::retry::RetryError::Fatal(mapped))
                            }
                        }
                        Ok(resp) => {
                            let status = resp.status();
                            if status.is_success() {
                                Ok(resp)
                            } else if crate::io::retry::is_retryable_status(status) {
                                let delay = policy.delay_for_response(attempt, resp.headers());
                                Err(crate::io::retry::RetryError::Retryable {
                                    source: format!("Ollama returned HTTP {}", status).into(),
                                    delay,
                                })
                            } else {
                                // Fatal: read the body so the error is diagnosable.
                                let body = resp.text().await.unwrap_or_default();
                                Err(crate::io::retry::RetryError::Fatal(
                                    format!("Ollama returned HTTP {}: {}", status, body).into(),
                                ))
                            }
                        }
                    }
                }
            })
            .await?;

            // Task 238: streaming NDJSON vs buffered single-JSON.
            // Reborrow the callback each round (short-lived, no cross-iteration borrow).
            let parsed: Value = if stream {
                read_streaming_response(resp, on_token.clone()).await?
            } else {
                resp.json().await.map_err(|e| {
                    let e: Box<dyn std::error::Error + Send + Sync> =
                        format!("failed to parse Ollama JSON response: {}", e).into();
                    e
                })?
            };

            // Task 236: real token metering from Ollama eval counts.
            // Local backends are $0, but the counts feed usage stats.
            if let Some(usage) = crate::router::spend::parse_ollama_usage(&parsed) {
                let backend = if base_url.contains("127.0.0.1")
                    || base_url.contains("localhost")
                    || base_url.contains("::1")
                {
                    crate::router::LLMBackend::LocalOllama
                } else {
                    crate::router::LLMBackend::LanOllama
                };
                crate::router::spend::note_api_usage(&backend, usage);
            }

            let msg = &parsed["message"];
            messages.push(msg.clone());

            if let Some(tool_calls) = msg["tool_calls"].as_array() {
                tool_rounds += 1;
                if tool_rounds > max_tool_rounds {
                    return Err("Ollama tool-call loop exceeded safety limit".into());
                }

                for tool in tool_calls {
                    let name = tool["function"]["name"].as_str().unwrap_or("");
                    let args = tool["function"]["arguments"].clone();
                    // H6 (task 383): dynamic (model-chosen) tool names can be
                    // `spawn_subagent` / `browser` / `mcp__*`, which need a
                    // worker context via their own `block_in_place`, so
                    // `spawn_blocking` would panic — `block_in_place` is the
                    // sanctioned mechanism and lets the runtime grow a
                    // replacement worker.
                    let name_owned = name.to_string();
                    let args_owned = args.clone();
                    let tool_result = tokio::task::block_in_place(|| {
                        crate::tools::execute(&name_owned, &args_owned)
                    });

                    // Basic error detection for tool failures
                    if tool_result.starts_with("Error") || tool_result.starts_with("Unknown tool") {
                        // Task 265 (secrets): the error string can echo
                        // tool input; log its length, not its content.
                        // The agent sees the full text in its own context.
                        warn!(
                            "Tool '{}' execution reported error ({} chars)",
                            name,
                            tool_result.len()
                        );
                    }

                    info!("Tool called: '{}' → {} chars", name, tool_result.len());

                    // Notify web UI that a tool was executed
                    let _ = bus.publish(crate::bus::Message {
                        to: "web_interface".to_string(),
                        from: "tool_executor".to_string(),
                        data: serde_json::json!({
                            "type": "tool_call",
                            "tool": name,
                            "args": args,
                            "result_preview": truncate(&tool_result, 200),
                        })
                        .to_string(),
                        timestamp: now_ms(),
                    });

                    // Task 335/338: an artifact tool success also publishes
                    // an artifact bus message so the web UI renders the
                    // artifact card inline (the model's text reply is
                    // separate and unchanged).
                    publish_artifact_if_saved(bus, backend_from, name, &args, &tool_result);

                    messages.push(json!({
                        "role":         "tool",
                        "tool_call_id": tool["id"],
                        "content":      truncate(&tool_result, MAX_TOOL_RESULT_CHARS),
                    }));
                }
                // Loop — send tool results back to the model.
            } else {
                // No tool calls → model produced its final answer.
                let content = msg["content"].as_str().unwrap_or("").to_string();
                if content.is_empty() {
                    // Task 334: log the raw message the model actually
                    // returned (truncated). The empty-content error used
                    // to discard it, so a live failure was undiagnosable
                    // — we could not tell a truly-empty reply from a
                    // `thinking`-only reply or a malformed tool call.
                    // (No secrets here: `msg` is model output, and the
                    // truncate keeps the log line bounded.)
                    let raw = serde_json::to_string(msg).unwrap_or_default();
                    warn!(
                        "Ollama empty content: model={} raw_msg={}",
                        model,
                        truncate(&raw, 500)
                    );
                    return Err("Ollama returned an empty content field".into());
                }
                return Ok(content);
            }
        }
    }

    // ── tool registry ─────────────────────────────────────────────────────────────

    /// Returns the JSON array of tools exposed to the model.
    pub fn default_tools() -> Value {
        crate::tools::tool_definitions()
    }

    /// Dispatch a tool call by name, returning the result as a plain string.
    pub fn execute_tool(name: &str, args: Value) -> String {
        crate::tools::execute(name, &args)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn test_execute_tool_read_log_missing() {
            let result = execute_tool("read_log", json!({"log_file": "nonexistent.md"}));
            assert!(result.contains("Error reading"));
        }

        fn test_execute_tool_send_email_placeholder() {
            let result = execute_tool(
                "send_email",
                json!({"to": "test@example.com", "subject": "Hi", "body": "Test"}),
            );
            assert!(result.contains("placeholder"));
        }

        fn test_execute_tool_unknown() {
            let result = execute_tool("unknown_tool", json!({}));
            assert!(result.contains("Unknown tool"));
        }

        fn test_truncate_short_string() {
            assert_eq!(truncate("short", 10), "short");
        }

        fn test_truncate_long_string() {
            let input = "very long string that should be truncated";
            let truncated = truncate(input, 10);
            assert_eq!(truncated, "very long ");
            assert!(truncated.len() <= 10);
        }

        fn test_truncate_unicode_boundary() {
            let input = "a💣b"; // 5 bytes
            let truncated = truncate(input, 4);
            assert_eq!(truncated, "a"); // Safe boundary
        }

        #[test]
        fn parse_artifact_saved_extracts_url_and_kind() {
            let (url, kind) = parse_artifact_saved(
                "✅ Artifact saved: /artifacts/network_map-20261115-0236.svg (svg, 1234 bytes)",
            )
            .expect("must parse");
            assert_eq!(url, "/artifacts/network_map-20261115-0236.svg");
            assert_eq!(kind, "svg");
        }

        #[test]
        fn parse_artifact_saved_rejects_non_artifact_results() {
            assert!(parse_artifact_saved("✅ Note 'x' saved to notes/x.md").is_none());
            assert!(parse_artifact_saved("Error: something broke").is_none());
            assert!(parse_artifact_saved("").is_none());
            assert!(parse_artifact_saved("✅ Artifact saved:  (, 0 bytes)").is_none());
            assert!(parse_artifact_saved("✅ Artifact saved: /artifacts/x.txt").is_none());
        }

        #[test]
        fn test_cap_history_keeps_prompt_and_recent() {
            let mut msgs: Vec<Value> = (0..50)
                .map(|i| json!({"role": "user", "content": format!("msg {}", i)}))
                .collect();
            msgs[0] = json!({"role": "user", "content": "ORIGINAL PROMPT"});
            cap_history(&mut msgs);
            assert_eq!(msgs.len(), MAX_HISTORY_MESSAGES);
            assert_eq!(msgs[0]["content"], "ORIGINAL PROMPT");
            assert_eq!(msgs[msgs.len() - 1]["content"], "msg 49");
        }

        #[test]
        fn test_cap_history_short_history_untouched() {
            let mut msgs: Vec<Value> = (0..5).map(|i| json!({"content": i})).collect();
            cap_history(&mut msgs);
            assert_eq!(msgs.len(), 5);
        }

        #[test]
        fn test_cap_history_drops_orphaned_tool_messages() {
            // GIVEN a history where the drain would leave a "tool" result at
            // index 1 with its assistant tool_call drained away:
            let mut msgs: Vec<Value> = (0..50)
                .map(|i| json!({"role": "user", "content": format!("msg {}", i)}))
                .collect();
            msgs[0] = json!({"role": "user", "content": "ORIGINAL PROMPT"});
            // Index 30 becomes index 1 after the drain (keep = 20).
            msgs[30] = json!({"role": "tool", "content": "orphaned result"});
            // WHEN the history is capped,
            cap_history(&mut msgs);
            // THEN the orphan is gone, the prompt survives, and the window
            // holds at most MAX_HISTORY_MESSAGES.
            assert_eq!(msgs[0]["content"], "ORIGINAL PROMPT");
            assert_ne!(msgs[1]["role"], "tool", "orphaned tool result survived");
            assert!(msgs.len() <= MAX_HISTORY_MESSAGES);
        }

        #[test]
        fn test_chat_request_json_carries_keep_alive() {
            // Cold-load fix (2026-11-11): every chat turn must ask Ollama
            // to hold the model resident, or it is evicted 5 min after
            // idle and the next turn pays a cold load.
            let messages = vec![json!({"role": "user", "content": "hi"})];
            let tools = json!([]);
            let body = chat_request_json("gpt-oss:20b", &messages, &tools, true);
            assert_eq!(body["keep_alive"], "1h");
            // And the rest of the body passes through unchanged.
            assert_eq!(body["model"], "gpt-oss:20b");
            assert_eq!(body["messages"], json!([{"role": "user", "content": "hi"}]));
            assert_eq!(body["tools"], json!([]));
            assert_eq!(body["stream"], true);
        }
    }
}

// ── tiny helpers ──────────────────────────────────────────────────────────────

/// Publish a structured error JSON to `"web_interface"`.
fn publish_error(bus: &Arc<Bus>, msg: &str) {
    let _ = bus.publish(Message {
        to: "web_interface".to_string(),
        from: "ollama".to_string(),
        data: json!({ "type": "error", "msg": msg }).to_string(),
        timestamp: now_ms(),
    });
}

/// Return at most `max` bytes of `s` (no panic on non-ASCII boundaries thanks
/// to `char_indices`).
fn truncate(s: &str, max: usize) -> &str {
    crate::utils::truncate_str(s, max)
}

// ── tests ─────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Bus;

    // ── Task 238: NDJSON stream parser ────────────────────────────────────

    #[test]
    fn stream_line_yields_token_in_order() {
        // GIVEN three NDJSON lines (two tokens + done):
        let lines = [
            r#"{"model":"m","created_at":"t","message":{"role":"assistant","content":"Hello"},"done":false}"#,
            r#"{"model":"m","created_at":"t","message":{"role":"assistant","content":" world"},"done":false}"#,
            r#"{"model":"m","created_at":"t","message":{"role":"assistant","content":""},"done":true,"prompt_eval_count":10,"eval_count":5}"#,
        ];
        // WHEN parsed in order,
        let mut tokens = Vec::new();
        let mut dones = Vec::new();
        for line in lines {
            let (token, done) = parse_stream_line(line).expect("line must parse");
            tokens.push(token);
            dones.push(done);
        }
        // THEN tokens arrive in order and only the last line is done:
        assert_eq!(tokens, vec!["Hello", " world", ""]);
        assert_eq!(dones, vec![false, false, true]);
        assert_eq!(tokens.concat(), "Hello world");
    }

    #[test]
    fn stream_line_skips_blanks_and_garbage() {
        assert!(parse_stream_line("").is_none());
        assert!(parse_stream_line("   \n").is_none());
        assert!(parse_stream_line("not json at all").is_none());
        // Valid JSON but no message.content -> empty token, not done.
        let (token, done) = parse_stream_line(r#"{"done":false}"#).unwrap();
        assert_eq!(token, "");
        assert!(!done);
    }

    #[test]
    fn stream_line_extracts_tool_calls_shape() {
        // Tool-call lines carry no content but the message shape survives
        // reassembly (read_streaming_response merges tool_calls from any
        // line, task 334 — not just the done line).
        let line = r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"read_log"}}]},"done":false}"#;
        let (token, done) = parse_stream_line(line).unwrap();
        assert_eq!(token, "");
        assert!(!done);
    }

    // ── model discovery ───────────────────────────────────────────────────────

    /// A port that is guaranteed closed: bind one, read it, drop the
    /// listener. M25: the old tests assumed port 19999 is never open,
    /// which is an environment assumption, not a fact.
    fn closed_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind for a closed port")
            .local_addr()
            .expect("listener addr")
            .port()
    }

    #[tokio::test]
    async fn test_fetch_available_models_unreachable() {
        ensure_crypto_provider();
        // Should return an Err, not panic, when Ollama is not running.
        let url = format!("http://127.0.0.1:{}", closed_port());
        let result = fetch_available_models(&url).await;
        assert!(result.is_err(), "Expected Err when Ollama is unreachable");
    }

    #[tokio::test]
    async fn test_check_model_exists_unreachable() {
        ensure_crypto_provider();
        // Should return Err (not panic) when Ollama is not reachable.
        let url = format!("http://127.0.0.1:{}", closed_port());
        let result = check_model_exists(&url, "llama3.2").await;
        assert!(result.is_err(), "Expected Err when Ollama is unreachable");
    }

    // ── health check ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_health_check_unreachable_port() {
        ensure_crypto_provider();
        // The port is closed by construction (see closed_port).
        let url = format!("http://127.0.0.1:{}", closed_port());
        let result = check_ollama_health(&url).await;
        assert!(!result, "closed port should be unreachable");
    }

    #[tokio::test]
    async fn test_health_check_invalid_host() {
        ensure_crypto_provider();
        let result = check_ollama_health("http://this.host.does.not.exist:11434").await;
        assert!(!result, "Non-existent host should fail health check");
    }

    // ── probe cache (task 178) ──────────────────────────────────────────────

    #[test]
    fn test_model_in_list_matching() {
        let models = vec!["llama3.2:latest".to_string(), "qwen3:4b".to_string()];
        assert!(model_in_list(&models, "llama3.2:latest")); // exact
        assert!(model_in_list(&models, "llama3.2")); // base-name match
        assert!(model_in_list(&models, "qwen3:4b"));
        assert!(!model_in_list(&models, "mistral"));
        assert!(!model_in_list(&models, ""));
    }

    #[tokio::test]
    async fn test_probe_cache_unreachable_and_invalidate() {
        ensure_crypto_provider();
        // Dead port → Unreachable; invalidate() must not panic and the
        // re-probe must also report Unreachable. One URL for both probes
        // (the probe result is cached per URL).
        let url = format!("http://127.0.0.1:{}", closed_port());
        let p1 = probe_ollama(&url).await;
        assert!(matches!(p1, OllamaProbe::Unreachable));
        invalidate_ollama_probe(&url);
        let p2 = probe_ollama(&url).await;
        assert!(matches!(p2, OllamaProbe::Unreachable));
    }

    // ── cold-load budget (2026-11-11) ─────────────────────────────────────

    #[test]
    // Deliberate guard on the timeout const: the assert is statically
    // true today, but it must fail loudly if someone lowers the budget.
    #[allow(clippy::assertions_on_constants)]
    fn test_request_timeout_covers_cold_load() {
        // gpt-oss-20b measured 53.6 s just to load on the .149 box
        // (62.5 s total for a two-word reply), and a real turn adds prompt
        // eval + generation on top. The chat timeout must clear that
        // budget with room to spare or a cold first turn dies mid-load.
        // (Warm calls are unaffected — this is a ceiling, not a delay.)
        assert!(
            REQUEST_TIMEOUT_SECS >= 300,
            "chat timeout {}s is too tight for a cold load (need >= 300s)",
            REQUEST_TIMEOUT_SECS
        );
    }

    #[test]
    fn test_chat_keep_alive_is_one_hour() {
        // Every chat turn asks Ollama to hold the model for 1 h, so active
        // use alone keeps a backend warm between keepalive heartbeats.
        assert_eq!(OLLAMA_KEEP_ALIVE, "1h");
    }

    #[tokio::test]
    async fn test_probe_client_fails_fast_on_hung_server() {
        ensure_crypto_provider();
        // A server that accepts the connection but never replies: the
        // probe client must give up in ~10 s, not wait out the 300 s chat
        // budget — otherwise a wedged Ollama stalls every turn on the
        // health probe before the real request is even attempted.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            // Accept one connection, then hold it open without replying.
            if let Ok((_stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(30));
            }
        });
        let client = probe_client();
        let start = std::time::Instant::now();
        let result = client.get(format!("http://{}/api/tags", addr)).send().await;
        let elapsed = start.elapsed();
        assert!(result.is_err(), "hung server must produce an error, got Ok");
        assert!(
            elapsed < Duration::from_secs(60),
            "probe client took {:?} on a hung server — must fail fast, not wait out the 300 s chat budget",
            elapsed
        );
    }

    // ── tool execution ────────────────────────────────────────────────────────

    #[test]
    fn test_execute_tool_read_log_missing() {
        let args = json!({"log_file": "logs/file_that_does_not_exist_xyz.md"});
        let result = tools::execute_tool("read_log", args);
        assert!(
            result.starts_with("Error reading"),
            "Expected an error message, got: {}",
            result
        );
    }

    #[test]
    fn test_execute_tool_send_email_placeholder() {
        let args = json!({
            "to": "test@example.com",
            "subject": "Test",
            "body": "Hello"
        });
        let result = tools::execute_tool("send_email", args);
        assert!(
            result.contains("SMTP") || result.contains("email_outbox") || result.contains("queued"),
            "Expected SMTP/outbox response, got: {}",
            result
        );
    }

    #[test]
    fn test_execute_tool_unknown() {
        let result = tools::execute_tool("totally_unknown_tool", json!({}));
        assert!(
            result.contains("Unknown tool"),
            "Expected 'Unknown tool' in response, got: {}",
            result
        );
    }

    // ── truncate helper ───────────────────────────────────────────────────────

    #[test]
    fn test_truncate_short_string() {
        assert_eq!(truncate("hello", 100), "hello");
    }

    #[test]
    fn test_truncate_long_string() {
        let s = "a".repeat(200);
        let result = truncate(&s, 120);
        assert_eq!(result.len(), 120);
    }

    #[test]
    fn test_truncate_unicode_boundary() {
        // "日本語" is 9 bytes (3 bytes per char).  Truncating at 5 bytes must
        // not panic and must stay at a valid char boundary.
        let s = "日本語test";
        let result = truncate(s, 5);
        assert!(s.is_char_boundary(result.len()));
    }

    // ── bus plumbing ──────────────────────────────────────────────────────────

    #[test]
    fn test_publish_error_does_not_panic() {
        let bus = Arc::new(Bus::new());
        // Subscribe so the router has somewhere to send the message.
        let _rx = bus.subscribe("web_interface");
        publish_error(&bus, "test error — should not panic");
    }

    // ── integration smoke-test (skipped in CI unless Ollama is running) ───────
    //
    // Run with:
    //   cargo test -- --ignored test_handle_ollama_live
    //
    #[tokio::test]
    #[ignore = "needs a live Ollama at localhost:11434"]
    async fn test_handle_ollama_live() {
        let bus = Arc::new(Bus::new());
        let _rx = bus.subscribe("test_sender");
        let _web_rx = bus.subscribe("web_interface");

        let message = Message {
            to: "ollama".to_string(),
            from: "test_sender".to_string(),
            data: "Say hello in exactly three words.".to_string(),
            timestamp: now_ms(),
        };

        let result =
            handle_ollama_message(message, &bus, "http://localhost:11434", "llama3.2", "test")
                .await;

        assert!(result.is_some(), "Expected a response from live Ollama");
        let text = result.unwrap();
        assert!(!text.is_empty(), "Response should not be empty");
        println!("Live Ollama response: {}", text);
    }
}

// ── OllamaLlm struct moved from src/llm/ollama.rs ───────────────────────────

pub mod llm {

    use super::OllamaRouter;
    #[allow(unused_imports)]
    use crate::utils::now_ms;

    #[allow(unused_imports)]
    use anyhow::{Result, anyhow};
    use async_trait::async_trait;
    use reqwest::Client;
    use serde_json::Value;
    use std::sync::Arc;

    // Imports needed for the OllamaLlm implementation
    #[allow(unused_imports)]
    use crate::cpu::interfaces::LlmInterface;
    #[allow(unused_imports)]
    use crate::hy_evo::genome::WorkflowGenome;
    #[allow(unused_imports)]
    use crate::hy_evo::reflection::ReflectionLlm;
    #[allow(unused_imports)]
    use crate::hy_evo::scoring::ExecutionMetrics;

    /// Ollama-backed LLM client.
    /// Implements `ReflectionLlm` so it can drive HyEvo reflection and evolution.
    #[derive(Clone)]
    pub struct OllamaLlm {
        client: Arc<Client>,
        router: Arc<OllamaRouter>,
    }

    impl OllamaLlm {
        pub fn new(router: Arc<OllamaRouter>) -> Self {
            // Shared client: explicit 300 s request timeout (cold-load
            // budget) instead of `Client::new()`, which has no timeout
            // at all and could hang forever on a wedged server.
            Self {
                client: Arc::new(super::shared_client()),
                router,
            }
        }

        /// Test-only constructor: same `call_ollama` path, but with a
        /// caller-supplied client so a test can use a short request
        /// timeout and prove the timeout fires without waiting out the
        /// 300 s production budget. Production code always uses `new()`
        /// (the shared client from `build_client`).
        #[cfg(test)]
        pub fn with_client(router: Arc<OllamaRouter>, client: Client) -> Self {
            Self {
                client: Arc::new(client),
                router,
            }
        }

        /// Low-level call to the Ollama `/api/generate` endpoint.
        async fn call_ollama(&self, prompt: &str) -> anyhow::Result<String> {
            // Task 405 (M15): no backends is an error, never a panic.
            // A HyEvo cycle with no Ollama configured used to die on
            // `.expect("No Ollama backends configured")` instead of
            // reporting the misconfiguration.
            let backend = self
                .router
                .default()
                .ok_or_else(|| anyhow::anyhow!("No Ollama backends configured"))?;

            let url = format!("{}/api/generate", backend.url);
            let model = backend.model.clone();

            let response = self
                .client
                .post(url)
                .json(&serde_json::json!({
                    "model": model,
                    "prompt": prompt,
                    "stream": false,
                    "keep_alive": super::OLLAMA_KEEP_ALIVE
                }))
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("Ollama request failed: {}", e))?;

            let json: Value = response
                .json()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to parse Ollama response: {}", e))?;

            let result = json["response"].as_str().unwrap_or("").to_string();
            Ok(result)
        }
    }

    #[async_trait]
    impl ReflectionLlm for OllamaLlm {
        /// Reflect on a completed workflow execution.
        /// Sends a structured prompt to Ollama describing the workflow and its metrics.
        async fn reflect(
            &self,
            workflow: &WorkflowGenome,
            metrics: &ExecutionMetrics,
        ) -> anyhow::Result<String> {
            let prompt = format!(
                "You are an AI agent runtime optimizer.\n\
             Reflect on the following workflow execution and suggest improvements.\n\n\
             Workflow ID: {}\n\
             Nodes: {}\n\n\
             Execution Metrics:\n\
             - Latency: {}ms\n\
             - LLM calls: {}\n\
             - Skill calls: {}\n\
             - Memory ops: {}\n\
             - Bus ops: {}\n\
             - Errors: {}\n\
             - Success: {}\n\n\
             Provide a concise reflection and list specific improvements as bullet points starting with '- '.",
                workflow.id,
                workflow.nodes.len(),
                metrics.latency_ms,
                metrics.llm_calls,
                metrics.skill_calls,
                metrics.memory_ops,
                metrics.bus_ops,
                metrics.errors,
                metrics.success,
            );

            self.call_ollama(&prompt).await
        }

        /// Suggest workflow evolution steps given LLM feedback and a genome description.
        async fn evolve_code(&self, feedback: &str, code: &str) -> anyhow::Result<String> {
            let prompt = format!(
                "You are an AI agent workflow optimizer.\n\
             Given the following performance feedback and current workflow description,\n\
             suggest concrete improvements as bullet points starting with '- '.\n\n\
             Feedback:\n{}\n\n\
             Current Workflow:\n{}",
                feedback, code
            );

            self.call_ollama(&prompt).await
        }
    }

    #[async_trait]
    impl LlmInterface for OllamaLlm {
        async fn call(
            &self,
            _model: &str,
            prompt: &str,
            _params: &Value,
        ) -> crate::hy_evo::node::NodeResult {
            match self.call_ollama(prompt).await {
                Ok(response) => crate::hy_evo::node::NodeResult::Text(response),
                Err(e) => crate::hy_evo::node::NodeResult::Error(format!("LLM call failed: {}", e)),
            }
        }

        async fn summarize(&self, text: &str) -> crate::hy_evo::node::NodeResult {
            let prompt = format!("Summarize the following text concisely:\n\n{}", text);
            match self.call_ollama(&prompt).await {
                Ok(summary) => crate::hy_evo::node::NodeResult::Text(summary),
                Err(e) => {
                    crate::hy_evo::node::NodeResult::Error(format!("Summarize failed: {}", e))
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::OllamaLlm;
        use super::OllamaRouter;
        use crate::hy_evo::reflection::ReflectionLlm;
        use std::sync::Arc;

        #[tokio::test]
        async fn no_backends_configured_returns_error_not_panic() {
            // Task 405 (M15): a HyEvo cycle with no Ollama configured
            // used to die on `.expect("No Ollama backends configured")`.
            // It must report the misconfiguration as an error instead.
            super::super::ensure_crypto_provider();
            let llm = OllamaLlm::new(Arc::new(OllamaRouter::new()));
            let err = llm
                .evolve_code("feedback", "code")
                .await
                .expect_err("no backends must be an error, not a panic or success");
            assert!(
                err.to_string().contains("No Ollama backends configured"),
                "error must name the problem: {}",
                err
            );
        }

        #[tokio::test]
        async fn unreachable_ollama_endpoint_returns_error_not_hang() {
            // Task 405 (M15): the client is the shared one with a 5 s
            // connect timeout and a 300 s request timeout (not
            // `Client::new()`, which has no timeout at all), so a dead
            // Ollama endpoint fails instead of stalling a HyEvo cycle
            // forever. The test uses a refused loopback port (127.0.0.1
            // is in the sandbox's no_proxy list, so the request goes
            // direct and fails fast): a literal blackhole IP would route
            // through the sandbox egress proxy, which swallows the
            // connect timeout and hangs past any test-side backstop.
            // The timeout itself lives in the shared client
            // (`build_client`, 5 s connect / 300 s request); this test
            // proves the call surfaces the failure as an error.
            super::super::ensure_crypto_provider();
            let mut router = OllamaRouter::new();
            router.add_backend("http://127.0.0.1:1".to_string(), "llama3.2".to_string());
            let llm = OllamaLlm::new(Arc::new(router));
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                llm.evolve_code("feedback", "code"),
            )
            .await;
            let result = result.expect("unreachable endpoint must resolve within 30 s");
            assert!(
                result.is_err(),
                "unreachable endpoint must error, not hang or succeed"
            );
        }

        #[tokio::test]
        async fn hung_ollama_endpoint_times_out() {
            // Task 405 (M15), reviewer follow-up: the refused-port test
            // above proves "unreachable -> error", but a refused
            // connection fails instantly regardless of timeout settings,
            // so it cannot prove the request timeout fires. This test
            // points a short-timeout client at a listener that accepts
            // and never responds: the only way the call finishes is the
            // request timeout. The production timeouts (5 s connect /
            // 300 s request in `build_client`) are unchanged; the short
            // timeout lives only in this test's client, injected via
            // `with_client`, and the elapsed-time bounds below prove
            // the timeout — not an instant failure and not a hang — is
            // what ended the call.
            super::super::ensure_crypto_provider();
            let listener =
                std::net::TcpListener::bind("127.0.0.1:0").expect("bind hang-test listener");
            let port = listener.local_addr().expect("listener addr").port();
            std::thread::spawn(move || {
                // Hold every accepted socket open forever without
                // reading or writing, so the server never answers.
                for stream in listener.incoming().flatten() {
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(3600));
                        drop(stream);
                    });
                }
            });
            let client = reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(2))
                .build()
                .expect("build hang-test client");
            let mut router = OllamaRouter::new();
            router.add_backend(format!("http://127.0.0.1:{port}"), "llama3.2".to_string());
            let llm = OllamaLlm::with_client(Arc::new(router), client);
            let start = std::time::Instant::now();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                llm.evolve_code("feedback", "code"),
            )
            .await;
            let elapsed = start.elapsed();
            let result = result.expect("hung endpoint must resolve within 30 s");
            result.expect_err("hung endpoint must error, not succeed");
            // The elapsed-time bounds are the proof the timeout fired:
            // the reqwest error Display carries no timeout detail
            // ("error sending request for url (...)"), so the string
            // cannot name it. A refused/instant failure returns in
            // milliseconds; a hang would hit the 30 s backstop. Landing
            // at ~2 s means the request timeout ended the call.
            assert!(
                elapsed >= std::time::Duration::from_secs(1),
                "call returned in {:?}, faster than the 2 s timeout — the timeout did not fire",
                elapsed
            );
            assert!(
                elapsed < std::time::Duration::from_secs(20),
                "call took {:?}, far past the 2 s timeout — it hung",
                elapsed
            );
        }
    }
}

#[cfg(test)]
mod measure_payload_tests {
    use super::extract_tool_calls;

    /// Task 334: the static tool payload sent to Ollama on every turn.
    /// Guards the two facts the desktop tool-call investigation
    /// established: the static schemas are small and clean (no
    /// `additionalProperties` / `$schema` / `anyOf` — those arrive only
    /// via raw MCP schemas), so a failure on tool questions is not the
    /// static payload. If this count grows a lot, re-check the small
    /// backends' tool-calling headroom.
    #[test]
    fn static_tool_payload_is_small_and_clean() {
        let defs = crate::tools::tool_definitions();
        let arr = defs.as_array().expect("tool_definitions is an array");
        let bytes = serde_json::to_string(&defs).unwrap().len();
        let raw = serde_json::to_string(&defs).unwrap();
        assert!(
            (20..=40).contains(&arr.len()),
            "static tool count drifted: {}",
            arr.len()
        );
        assert!(
            bytes < 50_000,
            "static tool payload grew past 50KB: {} bytes",
            bytes
        );
        assert_eq!(raw.matches("additionalProperties").count(), 0);
        assert_eq!(raw.matches("$schema").count(), 0);
        assert_eq!(raw.matches("anyOf").count(), 0);
    }

    /// Task 334: `extract_tool_calls` finds a tool call on a non-final
    /// (`done: false`) streaming line — the case the old reader dropped.
    #[test]
    fn extract_tool_calls_finds_non_final_line_call() {
        let line = r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"read_log"}}]},"done":false}"#;
        let tc = extract_tool_calls(line).expect("tool_calls must be found");
        assert_eq!(tc[0]["function"]["name"], "read_log");
        // Lines without tool_calls yield None.
        assert!(extract_tool_calls(r#"{"message":{"content":"hi"},"done":false}"#).is_none());
        assert!(extract_tool_calls("not json").is_none());
    }
}
