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

// ── Backend protocol kind (task 437) ────────────────────────────────────────

/// Wire protocol for one `[[backends]]` backend entry.
///
/// The section name is historical: entries named `server`/`desktop` stay put
/// (ladder, picker, routines and chat-command all key off those names), but
/// an entry may now speak either Ollama's native API or the
/// OpenAI-compatible API served by llama.cpp's `llama-server` (and by
/// Ollama's own `/v1` endpoints).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// Ollama native API (`/api/chat`, `/api/generate`, `/api/tags`).
    #[default]
    Ollama,
    /// OpenAI-compatible API (`/v1/chat/completions`, `/v1/models`).
    OpenAi,
}

impl BackendKind {
    /// Parse the optional `kind` config value. Absent means Ollama
    /// (back-compat with every pre-437 config); an unrecognised value is an
    /// error, never a silent fallback — a typo'd kind talking the wrong
    /// protocol would fail every turn with a confusing 404.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("ollama") => Ok(Self::Ollama),
            Some("openai") => Ok(Self::OpenAi),
            Some(other) => Err(format!(
                "unknown backend kind '{other}' (expected 'ollama' or 'openai')"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::OpenAi => "openai",
        }
    }

    /// Human label for logs/errors. Never carries the api_key.
    /// Task 447: kind=openai is llama.cpp llama-server in practice, so
    /// name it — a desktop failure must not read as an Ollama failure.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::OpenAi => "llama.cpp (OpenAI-compat)",
        }
    }

    /// Soft-coded display label for one backend entry (tasks 441/447):
    /// an explicit config `label` wins; otherwise kind-derived, e.g.
    /// "Ollama server" / "llama.cpp desktop". Routing ids never use this.
    pub fn display_label(self, name: &str, explicit: Option<&str>) -> String {
        if let Some(label) = explicit.map(str::trim).filter(|l| !l.is_empty()) {
            return label.to_string();
        }
        let software = match self {
            Self::Ollama => "Ollama",
            Self::OpenAi => "llama.cpp",
        };
        format!("{software} {name}")
    }
}

/// One parsed `[[backends]]` config entry (task 437).
#[derive(Debug, Clone)]
pub struct BackendConfig {
    pub name: String,
    pub url: String,
    pub model: String,
    pub kind: BackendKind,
    pub api_key: Option<String>,
    /// Optional display label (tasks 441/447); None = kind-derived.
    pub label: Option<String>,
    /// Task 490: per-model context settings (`context_limit` tokens,
    /// `compress_at` fraction, default 0.80) for the compressor.
    pub context: crate::context_compressor::ContextSettings,
}

/// Parse local backend entries from config TOML (tasks 437/447).
/// Canonical section is `[[backends]]`; `[[ollama]]` is a deprecated
/// alias kept so existing configs keep working. Both lists merge,
/// canonical entries first; a duplicate name keeps the first entry and
/// warns (never silently shadows). Invalid kind drops the entry with a
/// warning. Returns (backends, warnings) — caller prints warnings.
pub fn parse_backend_configs(config_str: &str) -> (Vec<BackendConfig>, Vec<String>) {
    let mut warnings = Vec::new();
    let root = match toml::from_str::<toml::Value>(config_str) {
        Ok(v) => v,
        Err(_) => return (Vec::new(), warnings),
    };
    let mut backends: Vec<BackendConfig> = Vec::new();
    for section in ["backends", "ollama"] {
        let Some(entries) = root.get(section).and_then(|o| o.as_array()) else {
            continue;
        };
        if section == "ollama" && !entries.is_empty() {
            warnings.push(
                "[[ollama]] is deprecated; rename the section to [[backends]] (entries still load)"
                    .to_string(),
            );
        }
        for entry in entries {
            let (Some(name), Some(url), Some(model)) = (
                entry.get("name").and_then(|v| v.as_str()),
                entry.get("url").and_then(|v| v.as_str()),
                entry.get("model").and_then(|v| v.as_str()),
            ) else {
                warnings.push(format!(
                    "[[{section}]] entry skipped: name, url and model are required"
                ));
                continue;
            };
            if backends.iter().any(|b| b.name == name) {
                warnings.push(format!(
                    "duplicate backend name '{name}' in [[{section}]] skipped; first entry wins"
                ));
                continue;
            }
            let kind = match BackendKind::parse(entry.get("kind").and_then(|k| k.as_str())) {
                Ok(k) => k,
                Err(e) => {
                    warnings.push(format!("[[{section}]] entry '{name}' skipped: {e}"));
                    continue;
                }
            };
            let label = entry
                .get("label")
                .and_then(|l| l.as_str())
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from);
            let api_key = entry
                .get("api_key")
                .and_then(|k| k.as_str())
                .filter(|k| !k.is_empty())
                .map(String::from);
            // Task 490: per-model context limit + compress_at (0.80
            // default). Invalid values warn and fall back to defaults.
            let context_limit = entry.get("context_limit").and_then(|v| v.as_integer());
            let compress_at = entry.get("compress_at").and_then(|v| v.as_float());
            for problem in
                crate::context_compressor::ContextSettings::validate(context_limit, compress_at)
            {
                warnings.push(format!("[[{section}]] entry '{name}': {problem}"));
            }
            let context =
                crate::context_compressor::ContextSettings::from_config(context_limit, compress_at);
            backends.push(BackendConfig {
                name: name.to_string(),
                url: url.to_string(),
                model: model.to_string(),
                kind,
                api_key,
                label,
                context,
            });
        }
    }
    (backends, warnings)
}

/// Attach `Authorization: Bearer <key>` when an api_key is configured
/// (llama-server `--api-key`). The key itself is never logged.
pub(crate) fn apply_auth(
    req: reqwest::RequestBuilder,
    api_key: Option<&str>,
) -> reqwest::RequestBuilder {
    match api_key {
        Some(key) if !key.is_empty() => req.bearer_auth(key),
        _ => req,
    }
}

// ── OllamaRouter ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct OllamaBackend {
    pub url: String,
    pub model: String,
    pub kind: BackendKind,
    pub api_key: Option<String>,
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
        self.add_backend_full(url, model, BackendKind::Ollama, None);
    }

    pub fn add_backend_full(
        &mut self,
        url: String,
        model: String,
        kind: BackendKind,
        api_key: Option<String>,
    ) {
        self.backends.push(OllamaBackend {
            url,
            model,
            kind,
            api_key,
        });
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
    let _ = crate::utils::install_ring_crypto_provider();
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

/// Cache key: kind + URL. The api_key is deliberately NOT part of the key
/// (secrets do not belong in cache keys/logs); a wrong key simply probes
/// Unreachable until the TTL or an invalidation clears it.
fn probe_cache_key(base_url: &str, kind: BackendKind) -> String {
    format!("{}|{}", kind.as_str(), base_url)
}

/// Health + model list for `base_url`, served from a 60s TTL cache.
/// One probe round trip (`/api/tags` or `/v1/models`) populates both.
async fn probe_backend(base_url: &str, kind: BackendKind, api_key: Option<&str>) -> OllamaProbe {
    let key = probe_cache_key(base_url, kind);
    if let Ok(cache) = probe_cache().lock()
        && let Some((probe, at)) = cache.get(&key)
        && at.elapsed() < PROBE_TTL
    {
        return probe.clone();
    }
    let probe = probe_backend_fresh(base_url, kind, api_key).await;
    if let Ok(mut cache) = probe_cache().lock() {
        cache.insert(key, (probe.clone(), std::time::Instant::now()));
    }
    probe
}

/// Single fresh probe (no cache). Ollama: `GET /api/tags` -> `models[].name`.
/// OpenAI-compat: `GET /v1/models` -> `data[].id` (llama-server and
/// Ollama's own `/v1` both serve this shape).
async fn probe_backend_fresh(
    base_url: &str,
    kind: BackendKind,
    api_key: Option<&str>,
) -> OllamaProbe {
    // Short-timeout probe client: a health check must fail fast, never
    // wait out the 300 s chat budget (see [`probe_client`]).
    let client = probe_client();
    let path = match kind {
        BackendKind::Ollama => "/api/tags",
        BackendKind::OpenAi => "/v1/models",
    };
    let url = format!("{base_url}{path}");
    let resp = match apply_auth(client.get(&url), api_key).send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() || e.is_connect() => return OllamaProbe::Unreachable,
        Err(e) => return OllamaProbe::Unknown(e.to_string()),
    };
    if !resp.status().is_success() {
        return OllamaProbe::Unreachable;
    }
    match resp.json::<Value>().await {
        Ok(json) => OllamaProbe::Healthy(parse_model_list(&json, kind)),
        Err(e) => OllamaProbe::Unknown(format!("failed to parse {path} JSON: {e}")),
    }
}

/// Extract model names from a probe response body, per protocol shape.
fn parse_model_list(json: &Value, kind: BackendKind) -> Vec<String> {
    match kind {
        BackendKind::Ollama => json["models"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m["name"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
        BackendKind::OpenAi => json["data"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// True when the backend at `base_url` looks usable right now.
/// Served from the 60s probe cache. `Unknown` counts as usable — only a
/// hard `Unreachable` (refused/timeout/non-2xx) counts as down.
pub async fn backend_reachable(base_url: &str, kind: BackendKind, api_key: Option<&str>) -> bool {
    !matches!(
        probe_backend(base_url, kind, api_key).await,
        OllamaProbe::Unreachable
    )
}

pub async fn ollama_reachable(base_url: &str) -> bool {
    backend_reachable(base_url, BackendKind::Ollama, None).await
}

/// Drop the cached probe so the next turn re-validates. Called when a real
/// request fails — the cache must not mask an outage.
pub fn invalidate_backend_probe(base_url: &str, kind: BackendKind) {
    if let Ok(mut cache) = probe_cache().lock() {
        cache.remove(&probe_cache_key(base_url, kind));
    }
}

pub fn invalidate_ollama_probe(base_url: &str) {
    invalidate_backend_probe(base_url, BackendKind::Ollama);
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
pub async fn check_backend_health(
    base_url: &str,
    kind: BackendKind,
    api_key: Option<&str>,
) -> bool {
    let path = match kind {
        BackendKind::Ollama => "/api/tags",
        BackendKind::OpenAi => "/v1/models",
    };
    match probe_backend(base_url, kind, api_key).await {
        OllamaProbe::Healthy(_) => {
            info!(
                "{} health-check ✅  ({}{} reachable)",
                kind.label(),
                base_url,
                path
            );
            true
        }
        OllamaProbe::Unreachable => {
            error!(
                "{} health-check ❌  unreachable: {}",
                kind.label(),
                base_url
            );
            false
        }
        OllamaProbe::Unknown(e) => {
            warn!("{} health-check ⚠️  inconclusive: {}", kind.label(), e);
            false
        }
    }
}

pub async fn check_ollama_health(base_url: &str) -> bool {
    check_backend_health(base_url, BackendKind::Ollama, None).await
}

// ── model discovery ───────────────────────────────────────────────────────────

/// Query the backend's model list (`/api/tags` or `/v1/models`).
pub async fn fetch_available_models_for(
    base_url: &str,
    kind: BackendKind,
    api_key: Option<&str>,
) -> Result<Vec<String>, String> {
    let client = probe_client();
    let path = match kind {
        BackendKind::Ollama => "/api/tags",
        BackendKind::OpenAi => "/v1/models",
    };
    let url = format!("{base_url}{path}");
    let resp = apply_auth(client.get(&url), api_key)
        .send()
        .await
        .map_err(|e| format!("Failed to reach {} {path}: {e}", kind.label()))?;
    if !resp.status().is_success() {
        return Err(format!(
            "{} {path} returned HTTP {}",
            kind.label(),
            resp.status()
        ));
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse {path} JSON: {e}"))?;
    Ok(parse_model_list(&json, kind))
}

pub async fn fetch_available_models(base_url: &str) -> Result<Vec<String>, String> {
    fetch_available_models_for(base_url, BackendKind::Ollama, None).await
}

/// Return `true` if `model` is present in the backend's model list.
/// Exact match, or base-name match (`"llama3.2"` ~ `"llama3.2:latest"`).
pub async fn check_model_exists_for(
    base_url: &str,
    model: &str,
    kind: BackendKind,
    api_key: Option<&str>,
) -> Result<bool, String> {
    let available = fetch_available_models_for(base_url, kind, api_key).await?;
    Ok(model_in_list(&available, model))
}

pub async fn check_model_exists(base_url: &str, model: &str) -> Result<bool, String> {
    check_model_exists_for(base_url, model, BackendKind::Ollama, None).await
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
    handle_backend_message(
        message,
        bus,
        base_url,
        model,
        backend_name,
        BackendKind::Ollama,
        None,
        None,
    )
    .await
}

/// Kind-aware bus entry point (task 437). Same flow as
/// [`handle_ollama_message`], speaking the entry's protocol.
#[allow(clippy::too_many_arguments)]
pub async fn handle_backend_message(
    message: Message,
    bus: &Arc<Bus>,
    base_url: &str,
    model: &str,
    backend_name: &str,
    kind: BackendKind,
    api_key: Option<&str>,
    explicit_label: Option<&str>,
) -> Option<String> {
    // Tasks 441/447: every user-facing/log line names the actual source.
    let display = kind.display_label(backend_name, explicit_label);
    info!(
        "{} ← from='{}' data='{}'",
        display,
        message.from,
        truncate(&message.data, 120)
    );

    let client = shared_client();

    // ── 1+2. health check + model validation (single cached probe) ────────────
    // One `/api/tags` round trip (amortized over PROBE_TTL) covers both the
    // reachability check and the model-availability check that used to cost
    // 2–3 sequential round trips per turn.
    log::debug!("[ollama_{}] probing {} ...", backend_name, base_url);
    match probe_backend(base_url, kind, api_key).await {
        OllamaProbe::Healthy(models) => {
            log::info!("[ollama_{}] {} reachable ✅", backend_name, display);
            if !model_in_list(&models, model) {
                let list = if models.is_empty() {
                    match kind {
                        BackendKind::Ollama => {
                            "  (no models found — run `ollama pull <model>` first)".to_string()
                        }
                        BackendKind::OpenAi => {
                            "  (no models reported — is llama-server running with a model loaded?)"
                                .to_string()
                        }
                    }
                } else {
                    models
                        .iter()
                        .map(|m| format!("  • {}", m))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let err = match kind {
                    BackendKind::Ollama => format!(
                        "Model '{}' is NOT installed in Ollama.\n\
                         Fix: update config.toml  →  [ollama] model = \"<name>\"\n\
                              or run: ollama pull {}\n\
                             Available models:\n{}",
                        model, model, list
                    ),
                    BackendKind::OpenAi => format!(
                        "Model '{}' is NOT served by {} at {}.\n\
                         Fix: update the [[backends]] entry model in config.toml, \
                         or start llama-server with that model.\n\
                         Available models:\n{}",
                        model, display, base_url, list
                    ),
                };
                error!("{}", err);
                publish_error(bus, &err);
                return None;
            }
            info!("Model '{}' is available in {} ✅", model, display);
            log::info!("[ollama_{}] model '{}' exists ✅", backend_name, model);
        }
        OllamaProbe::Unreachable => {
            let err = match kind {
                BackendKind::Ollama => format!(
                    "Ollama is not reachable at '{}'.\n\
                     Common causes:\n\
                     • Ollama not running on that machine\n\
                     • Firewall blocking the port\n\
                     • Ollama bound only to 127.0.0.1 (default). Fix: set OLLAMA_HOST=0.0.0.0 before starting Ollama, or use `ollama serve --host 0.0.0.0`\n\
                     • Wrong IP in config.toml for this backend",
                    base_url
                ),
                BackendKind::OpenAi => format!(
                    "{} is not reachable at '{}'.\n\
                     Common causes:\n\
                     • llama-server not running on that machine\n\
                     • Firewall blocking the port (allow it on LAN only)\n\
                     • llama-server bound only to 127.0.0.1. Fix: start it with --host 0.0.0.0\n\
                     • Wrong IP/port in config.toml, or api_key does not match --api-key",
                    display, base_url
                ),
            };
            error!("{}", err);
            publish_error(bus, &err);
            return None;
        }
        OllamaProbe::Unknown(e) => {
            // If we can't even check, log a warning and try anyway.
            warn!(
                "Could not verify {} health/model availability ({}). Proceeding — may get a 404.",
                display, e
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
        kind,
        api_key,
    )
    .await
    {
        // SUCCESS — Ollama returned a valid response
        Ok((response, stats)) => {
            info!("{} ✅  replied — {} chars", display, response.len());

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
                    "stats": stats,
                })
                .to_string(),
                timestamp: now_ms(),
            };

            // Publish to CPU (single source of truth for responses).
            // Task 265: server diagnostic → log::, not println!.
            info!(
                "[ollama_{}] ✅ SUCCESS from {}, publishing llm_response to 'cpu' ({} chars)",
                backend_name,
                display,
                response.len()
            );
            if let Err(e) = bus.publish(response_msg.clone()) {
                let error_msg = format!("{} failed to publish LLM response: {}", display, e);
                log_to_file(&error_msg);
                error!("{}", error_msg);
            } else {
                debug!("{} published LLM response to CPU", display);
                log_to_file(&format!("{} published LLM response to CPU", display));
            }

            // REMOVED: direct publish to web_interface to avoid duplicate replies.
            // The CPU forwarder will handle turning llm_response into llm_output.

            Some(response)
        }

        Err(e) => {
            let last_err = e.to_string();
            warn!("{} turn failed: {}", display, last_err);
            // Task 265: the println! duplicate of the warn! above is
            // gone — one report per failure, through log::.

            // A 404 "model not found" is already failed-fast inside the
            // per-round retry; log the hint so the operator sees the fix.
            if last_err.contains("404")
                || (last_err.to_lowercase().contains("model")
                    && last_err.to_lowercase().contains("not found"))
            {
                error!(
                    "Model '{}' not found in {}. \
                     Check config.toml [[backends]] model{}.",
                    model,
                    display,
                    match kind {
                        BackendKind::Ollama => format!(" or run `ollama pull {model}`"),
                        BackendKind::OpenAi => " or start llama-server with that model".to_string(),
                    }
                );
            }

            // The server may have gone away: drop the cached probe so the
            // next turn re-validates instead of trusting a stale "healthy".
            invalidate_backend_probe(base_url, kind);
            let err = format!("{} failed: {}", display, last_err);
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
#[allow(clippy::too_many_arguments)]
async fn call_ollama(
    client: &Client,
    base_url: &str,
    model: &str,
    prompt: &str,
    bus: &Arc<Bus>,
    backend_from: &str,
    on_token: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
    kind: BackendKind,
    api_key: Option<&str>,
) -> Result<
    (String, Option<crate::router::spend::ReplyStats>),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let tool_defs = crate::tools::commander_tool_definitions();
    tools::call_ollama_tools(tools::CallOllamaToolsArgs {
        client,
        base_url,
        model,
        prompt,
        tools: tool_defs,
        bus,
        backend_from,
        on_token,
        kind,
        api_key: api_key.map(String::from),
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

// ── OpenAI-compat wire translation (task 437) ────────────────────────────────
//
// Internal history stays in the shape the Ollama path already uses
// (`{role, content, tool_calls:[{id, function:{name, arguments}}]}`), with
// one difference on the OpenAI wire: `function.arguments` is a JSON
// *string*, assistant `content` may be null, and streaming arrives as SSE
// `data:` lines with tool-call *deltas* that must be reassembled by index.

/// Normalise one OpenAI assistant message into the internal shape:
/// content always a string, tool_calls with string arguments preserved
/// verbatim (so echoing history re-serialises exactly what the model sent).
pub(crate) fn normalize_openai_message(msg: &Value) -> Value {
    let content = msg
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    let mut out = json!({ "role": "assistant", "content": content });
    if let Some(calls) = msg.get("tool_calls").and_then(|t| t.as_array())
        && !calls.is_empty()
    {
        let normalized: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(i, call)| {
                let id = call
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{i}"));
                let name = call["function"]["name"].as_str().unwrap_or("");
                let arguments = match &call["function"]["arguments"] {
                    Value::String(s) => s.clone(),
                    Value::Null => "{}".to_string(),
                    other => other.to_string(),
                };
                json!({
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": arguments }
                })
            })
            .collect();
        out["tool_calls"] = Value::Array(normalized);
    }
    out
}

/// Normalise a whole non-streaming `/v1/chat/completions` response into
/// `{message, usage}` — the shape the tool loop already consumes.
pub(crate) fn normalize_openai_response(parsed: &Value) -> Value {
    let msg = &parsed["choices"][0]["message"];
    let mut out = json!({ "message": normalize_openai_message(msg) });
    if let Some(usage) = parsed.get("usage") {
        out["usage"] = usage.clone();
    }
    out
}

/// Parse tool-call arguments for execution: OpenAI sends a JSON string,
/// Ollama sends an object. Invalid JSON is passed through as a string so
/// the tool layer reports it instead of silently executing with `{}`.
pub(crate) fn tool_arguments_value(arguments: &Value) -> Value {
    match arguments {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone())),
        other => other.clone(),
    }
}

/// Repair tool-call pairing in a history about to be sent (task 505.7).
///
/// OpenAI-compat backends reject (HTTP 400) any assistant `tool_calls`
/// message whose calls do not each have an immediately following
/// `tool` result. Orphans arise three ways: the round-cap / repeat
/// grace round pushes a user stop message after unexecuted calls,
/// the context compressor summarizes away one side of a pair, and
/// the sliding history cap drains between call and result. Repair:
/// insert a synthetic "not executed" result for every call missing
/// one (contiguous with any real results), and drop `tool` messages
/// that do not answer the immediately preceding assistant calls.
/// Well-formed histories pass through unchanged.
pub(crate) fn repair_tool_call_history(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
        if role == "tool" {
            // Stray result: its call was summarized/drained away, or it
            // does not follow its assistant message. Drop it — sending
            // it is a 400 on strict backends and noise to the model.
            i += 1;
            continue;
        }
        out.push(m.clone());
        i += 1;
        if role != "assistant" {
            continue;
        }
        let Some(calls) = m
            .get("tool_calls")
            .and_then(|t| t.as_array())
            .filter(|a| !a.is_empty())
        else {
            continue;
        };
        let call_ids: Vec<Value> = calls.iter().map(|c| c["id"].clone()).collect();
        // Consume the contiguous tool-result block, keeping results
        // that answer these calls (first result per id wins).
        let mut answered: Vec<Value> = Vec::new();
        while i < messages.len() && messages[i].get("role").and_then(|r| r.as_str()) == Some("tool")
        {
            let id = messages[i]["tool_call_id"].clone();
            if call_ids.contains(&id) && !answered.contains(&id) {
                answered.push(id);
                out.push(messages[i].clone());
            }
            i += 1;
        }
        for id in &call_ids {
            if !answered.contains(id) {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": "Tool call was not executed (tool budget exhausted or history compressed). No result is available."
                }));
            }
        }
    }
    out
}

/// Prepare history for the OpenAI wire: assistant tool_calls get
/// `type:"function"` and string arguments; null content becomes "".
/// Tool-call pairing is repaired first (task 505.7).
pub(crate) fn messages_for_openai(messages: &[Value]) -> Vec<Value> {
    repair_tool_call_history(messages)
        .iter()
        .map(|m| {
            let mut m = m.clone();
            if m.get("content").map(|c| c.is_null()).unwrap_or(false) {
                m["content"] = json!("");
            }
            if let Some(calls) = m.get_mut("tool_calls").and_then(|t| t.as_array_mut()) {
                for call in calls.iter_mut() {
                    if call.get("type").is_none() {
                        call["type"] = json!("function");
                    }
                    let args = call["function"]["arguments"].clone();
                    if !args.is_string() {
                        call["function"]["arguments"] = json!(args.to_string());
                    }
                }
            }
            m
        })
        .collect()
}

/// One parsed SSE line from a streaming `/v1/chat/completions` response.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct OpenAiStreamEvent {
    pub content: String,
    /// Raw `delta.tool_calls` array (fragments, reassembled by index).
    pub tool_call_deltas: Option<Value>,
    pub usage: Option<Value>,
    pub done: bool,
}

/// Parse one SSE line. Returns None for blanks/comments/non-data lines.
pub(crate) fn parse_openai_sse_line(line: &str) -> Option<OpenAiStreamEvent> {
    let line = line.trim();
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" {
        return Some(OpenAiStreamEvent {
            done: true,
            ..Default::default()
        });
    }
    if data.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(data).ok()?;
    let delta = &v["choices"][0]["delta"];
    Some(OpenAiStreamEvent {
        content: delta["content"].as_str().unwrap_or("").to_string(),
        tool_call_deltas: delta.get("tool_calls").cloned(),
        usage: v.get("usage").filter(|u| !u.is_null()).cloned(),
        done: false,
    })
}

/// Consume a streaming OpenAI-compat response (SSE), invoking `on_token`
/// per content token. Tool-call deltas are reassembled by `index`
/// (id/name arrive once, argument fragments concatenate). Returns the
/// same `{message, usage}` shape as [`normalize_openai_response`].
async fn read_openai_streaming_response(
    resp: reqwest::Response,
    on_token: Option<std::sync::Arc<dyn Fn(String) + Send + Sync>>,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let mut content = String::new();
    let mut usage: Option<Value> = None;
    // index -> (id, name, arguments-so-far)
    let mut calls: std::collections::BTreeMap<u64, (String, String, String)> =
        std::collections::BTreeMap::new();
    let mut buf = String::new();
    let mut resp = resp;
    let handle_line =
        |line: &str,
         content: &mut String,
         usage: &mut Option<Value>,
         calls: &mut std::collections::BTreeMap<u64, (String, String, String)>| {
            let Some(ev) = parse_openai_sse_line(line) else {
                return;
            };
            if !ev.content.is_empty() {
                content.push_str(&ev.content);
                if let Some(cb) = on_token.as_ref() {
                    cb(ev.content.clone());
                }
            }
            if let Some(u) = ev.usage {
                *usage = Some(u);
            }
            if let Some(deltas) = ev.tool_call_deltas.as_ref().and_then(|d| d.as_array()) {
                for d in deltas {
                    let idx = d["index"].as_u64().unwrap_or(0);
                    let entry = calls.entry(idx).or_default();
                    if let Some(id) = d["id"].as_str()
                        && !id.is_empty()
                    {
                        entry.0 = id.to_string();
                    }
                    if let Some(name) = d["function"]["name"].as_str()
                        && !name.is_empty()
                    {
                        entry.1 = name.to_string();
                    }
                    if let Some(frag) = d["function"]["arguments"].as_str() {
                        entry.2.push_str(frag);
                    }
                }
            }
        };
    loop {
        let chunk = resp.chunk().await.map_err(|e| {
            let e: Box<dyn std::error::Error + Send + Sync> =
                format!("stream read error: {}", e).into();
            e
        })?;
        let Some(bytes) = chunk else { break };
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = buf.find('\n') {
            let line: String = buf.drain(..=nl).collect();
            handle_line(&line, &mut content, &mut usage, &mut calls);
        }
    }
    if !buf.trim().is_empty() {
        handle_line(&buf.clone(), &mut content, &mut usage, &mut calls);
    }

    let mut message = json!({ "role": "assistant", "content": content });
    if !calls.is_empty() {
        let tool_calls: Vec<Value> = calls
            .into_iter()
            .map(|(idx, (id, name, arguments))| {
                json!({
                    "id": if id.is_empty() { format!("call_{idx}") } else { id },
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": if arguments.is_empty() { "{}".to_string() } else { arguments }
                    }
                })
            })
            .collect();
        message["tool_calls"] = Value::Array(tool_calls);
    }
    let mut parsed = json!({ "message": message });
    if let Some(u) = usage {
        parsed["usage"] = u;
    }
    Ok(parsed)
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
                    for k in [
                        "prompt_eval_count",
                        "eval_count",
                        "eval_duration",
                        "prompt_eval_duration",
                    ] {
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
    pub(crate) const MAX_TOOL_RESULT_CHARS: usize = 8_000;

    /// Sliding-window cap on the message history sent to Ollama: the original
    /// user prompt (index 0) plus the most recent turns. Task 490: raised
    /// 21 -> 121 — the context compressor (per-model context_limit x
    /// compress_at) is now the real bound; this cap only stops a runaway
    /// tool loop from growing messages without limit between compressions.
    pub(crate) const MAX_HISTORY_MESSAGES: usize = 121;

    /// Drop the oldest middle messages, always keeping the original user
    /// prompt (index 0) and the most recent `MAX_HISTORY_MESSAGES - 1`.
    ///
    /// A drain can land between an assistant message carrying `tool_calls`
    /// and its `tool`-role result, orphaning one side of the pair. After
    /// draining, drop any leading `tool` messages left without their call —
    /// a result with no call is confusing to the model.
    pub(crate) fn cap_history(messages: &mut Vec<Value>) {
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
        chat_request_json_for(BackendKind::Ollama, model, messages, tools, stream)
    }

    /// Request body per protocol (task 437). OpenAI-compat: no
    /// `keep_alive` (llama-server holds the model resident), history
    /// translated to the OpenAI wire shape, and streaming asks for the
    /// final usage chunk (`stream_options.include_usage`).
    fn chat_request_json_for(
        kind: BackendKind,
        model: &str,
        messages: &[Value],
        tools: &Value,
        stream: bool,
    ) -> Value {
        match kind {
            BackendKind::Ollama => json!({
                "model": model,
                "messages": repair_tool_call_history(messages),
                "tools": tools,
                "stream": stream,
                "keep_alive": super::OLLAMA_KEEP_ALIVE,
            }),
            BackendKind::OpenAi => {
                let mut body = json!({
                    "model": model,
                    "messages": messages_for_openai(messages),
                    "tools": tools,
                    "stream": stream,
                });
                if stream {
                    body["stream_options"] = json!({ "include_usage": true });
                }
                body
            }
        }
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
        pub kind: BackendKind,
        pub api_key: Option<String>,
    }

    pub async fn call_ollama_tools(
        args: CallOllamaToolsArgs<'_>,
    ) -> Result<
        (String, Option<crate::router::spend::ReplyStats>),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let CallOllamaToolsArgs {
            client,
            base_url,
            model,
            prompt,
            tools,
            bus,
            backend_from,
            on_token,
            kind,
            api_key,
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
        let max_tool_rounds = crate::io::ollama::llm_impl::DEFAULT_MAX_TOOL_ROUNDS;
        let mut tool_rounds = 0usize;
        let mut force_final = false;
        let mut last_sig = String::new();
        let mut repeat_count = 0usize;
        let started = std::time::Instant::now();
        let mut total_usage = crate::router::spend::TokenUsage::default();
        let mut total_eval_ns: u64 = 0;

        // Task 238: streaming enabled once, outside the loop (avoids
        // borrow-across-iterations issues with the callback).
        let stream = on_token.is_some();

        loop {
            // Task 490: context compressor — at compress_at (default
            // 80%) of this model's context_limit, summarize the oldest
            // middle messages deterministically (system + recent kept).
            crate::context_compressor::compress_messages(
                &mut messages,
                crate::context_compressor::settings_for_model(model),
            );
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
            let empty_tools = json!([]);
            let request_body = chat_request_json_for(
                kind,
                model,
                &messages,
                if force_final { &empty_tools } else { &tools },
                stream,
            );
            let policy = crate::io::retry::RetryPolicy::default();
            let client_owned: reqwest::Client = (*client).clone();
            let api_key_owned = api_key.clone();
            let resp = crate::io::retry::retry_with_backoff(&policy, |attempt| {
                let client = client_owned.clone();
                let url = match kind {
                    BackendKind::Ollama => format!("{}/api/chat", base_url),
                    BackendKind::OpenAi => format!("{}/v1/chat/completions", base_url),
                };
                let body = request_body.clone();
                let api_key = api_key_owned.clone();
                async move {
                    let req = apply_auth(client.post(url).json(&body), api_key.as_deref());
                    match req.send().await {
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
                                    source: format!("{} returned HTTP {}", kind.label(), status)
                                        .into(),
                                    delay,
                                })
                            } else {
                                // Fatal: read the body so the error is diagnosable.
                                let body = resp.text().await.unwrap_or_default();
                                Err(crate::io::retry::RetryError::Fatal(
                                    format!("{} returned HTTP {}: {}", kind.label(), status, body)
                                        .into(),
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
                match kind {
                    BackendKind::Ollama => read_streaming_response(resp, on_token.clone()).await?,
                    BackendKind::OpenAi => {
                        read_openai_streaming_response(resp, on_token.clone()).await?
                    }
                }
            } else {
                let raw: Value = resp.json().await.map_err(|e| {
                    let e: Box<dyn std::error::Error + Send + Sync> =
                        format!("failed to parse {} JSON response: {}", kind.label(), e).into();
                    e
                })?;
                match kind {
                    BackendKind::Ollama => raw,
                    BackendKind::OpenAi => normalize_openai_response(&raw),
                }
            };

            // Task 236: real token metering from Ollama eval counts.
            // Local backends are $0, but the counts feed usage stats.
            let usage = match kind {
                BackendKind::Ollama => crate::router::spend::parse_ollama_usage(&parsed),
                BackendKind::OpenAi => crate::router::spend::parse_openai_usage(&parsed),
            };
            if let Some(usage) = usage {
                total_usage.prompt_tokens += usage.prompt_tokens;
                total_usage.completion_tokens += usage.completion_tokens;
                total_eval_ns += parsed["eval_duration"].as_u64().unwrap_or(0);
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

            if let Some(tool_calls) = msg["tool_calls"].as_array().filter(|a| !a.is_empty()) {
                tool_rounds += 1;
                let sig = serde_json::to_string(tool_calls).unwrap_or_default();
                if sig == last_sig {
                    repeat_count += 1;
                } else {
                    repeat_count = 1;
                    last_sig = sig;
                }
                if force_final {
                    return Err(format!(
                        "{} tool-call loop exceeded safety limit (rounds_used={} max={})",
                        kind.label(),
                        tool_rounds,
                        max_tool_rounds
                    )
                    .into());
                }
                if tool_rounds > max_tool_rounds || repeat_count >= 3 {
                    force_final = true;
                    // Task 505.7: answer the unexecuted calls first — a user
                    // message directly after tool_calls orphans them and
                    // strict OpenAI-compat backends reject with HTTP 400.
                    for tool in tool_calls {
                        messages.push(json!({"role":"tool","tool_call_id":tool["id"],"content":"Tool call was not executed: tool budget exhausted or repeated calls."}));
                    }
                    messages.push(json!({"role":"user","content":"Stop calling tools. You have used your tool budget or are repeating calls. Give your final answer now from the tool results above; state plainly anything you could not finish."}));
                    continue;
                }

                for tool in tool_calls {
                    let name = tool["function"]["name"].as_str().unwrap_or("");
                    // OpenAI wire: arguments is a JSON string; Ollama: object.
                    let args = tool_arguments_value(&tool["function"]["arguments"]);
                    // H6 (task 383): dynamic (model-chosen) tool names can be
                    // `spawn_subagent` / `browser` / `mcp__*`, which need a
                    // worker context via their own `block_in_place`, so
                    // `spawn_blocking` would panic — `block_in_place` is the
                    // sanctioned mechanism and lets the runtime grow a
                    // replacement worker.
                    let name_owned = name.to_string();
                    let args_owned = args.clone();
                    let tool_result = tokio::task::block_in_place(|| {
                        // Task 503: model-loop context enables tool refs.
                        crate::tool_refs::with_context(
                            crate::tool_refs::ToolContext::commander(
                                crate::tool_refs::BackendClass::Local,
                            ),
                            || crate::tools::execute(&name_owned, &args_owned),
                        )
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
                        "{} empty content: model={} raw_msg={}",
                        kind.label(),
                        model,
                        truncate(&raw, 500)
                    );
                    return Err(format!("{} returned an empty content field", kind.label()).into());
                }
                let stats = crate::router::spend::reply_stats(
                    total_usage,
                    started.elapsed(),
                    (total_eval_ns > 0).then_some(total_eval_ns),
                );
                return Ok((content, stats));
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
            let total = MAX_HISTORY_MESSAGES + 29;
            let mut msgs: Vec<Value> = (0..total)
                .map(|i| json!({"role": "user", "content": format!("msg {}", i)}))
                .collect();
            msgs[0] = json!({"role": "user", "content": "ORIGINAL PROMPT"});
            cap_history(&mut msgs);
            assert_eq!(msgs.len(), MAX_HISTORY_MESSAGES);
            assert_eq!(msgs[0]["content"], "ORIGINAL PROMPT");
            assert_eq!(
                msgs[msgs.len() - 1]["content"],
                format!("msg {}", total - 1)
            );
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
            let total = MAX_HISTORY_MESSAGES + 29;
            let mut msgs: Vec<Value> = (0..total)
                .map(|i| json!({"role": "user", "content": format!("msg {}", i)}))
                .collect();
            msgs[0] = json!({"role": "user", "content": "ORIGINAL PROMPT"});
            // First kept tail index becomes index 1 after the drain.
            let orphan_idx = total - (MAX_HISTORY_MESSAGES - 1);
            msgs[orphan_idx] = json!({"role": "tool", "content": "orphaned result"});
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

        #[test]
        fn test_openai_chat_request_json_has_no_keep_alive() {
            // Task 437: llama-server holds its model resident; the
            // Ollama-only keep_alive field must not leak onto the wire,
            // and streaming must ask for the final usage chunk.
            let messages = vec![json!({"role": "user", "content": "hi"})];
            let body = chat_request_json_for(
                BackendKind::OpenAi,
                "gemma-4-26b",
                &messages,
                &json!([]),
                true,
            );
            assert!(body.get("keep_alive").is_none());
            assert_eq!(body["stream_options"]["include_usage"], true);
            let body = chat_request_json_for(
                BackendKind::OpenAi,
                "gemma-4-26b",
                &messages,
                &json!([]),
                false,
            );
            assert!(body.get("stream_options").is_none());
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

    #[test]
    fn display_label_follows_kind_and_explicit_config() {
        // Tasks 441/447: errors/UI name the actual source, soft-coded.
        assert_eq!(
            BackendKind::Ollama.display_label("server", None),
            "Ollama server"
        );
        assert_eq!(
            BackendKind::OpenAi.display_label("desktop", None),
            "llama.cpp desktop"
        );
        assert_eq!(
            BackendKind::OpenAi.display_label("desktop", Some(" ASUS llama ")),
            "ASUS llama"
        );
        // Blank explicit label falls back to kind-derived.
        assert_eq!(
            BackendKind::OpenAi.display_label("desktop", Some("  ")),
            "llama.cpp desktop"
        );
        assert!(BackendKind::OpenAi.label().contains("llama.cpp"));
    }

    #[test]
    fn parse_backends_canonical_and_deprecated_alias_merge() {
        // Canonical [[backends]] only.
        let (b, w) = parse_backend_configs(
            "[[backends]]\nname='desktop'\nurl='http://x:8080'\nmodel='m'\nkind='openai'\n",
        );
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].kind, BackendKind::OpenAi);
        assert!(w.is_empty(), "{w:?}");
        // Deprecated [[ollama]] only still loads, with a rename warning.
        let (b, w) =
            parse_backend_configs("[[ollama]]\nname='server'\nurl='http://x:11434'\nmodel='m'\n");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].kind, BackendKind::Ollama);
        assert!(w.iter().any(|x| x.contains("deprecated")), "{w:?}");
        // Both merge, canonical first; duplicate name keeps first + warns.
        let (b, w) = parse_backend_configs(
            "[[ollama]]\nname='desktop'\nurl='http://old:11434'\nmodel='old'\n\
             [[backends]]\nname='desktop'\nurl='http://x:8080'\nmodel='m'\nkind='openai'\n\
             [[backends]]\nname='server'\nurl='http://x:11434'\nmodel='m'\n",
        );
        let names: Vec<&str> = b.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["desktop", "server"]);
        assert_eq!(b[0].url, "http://x:8080");
        assert!(w.iter().any(|x| x.contains("duplicate")), "{w:?}");
        // Invalid kind drops entry with warning; garbage config is empty.
        let (b, w) = parse_backend_configs(
            "[[backends]]\nname='x'\nurl='http://x'\nmodel='m'\nkind='bogus'\n",
        );
        assert!(
            b.is_empty() && w.iter().any(|x| x.contains("bogus")),
            "{w:?}"
        );
        assert!(parse_backend_configs("not toml [[[").0.is_empty());
    }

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
        let p1 = probe_backend(&url, BackendKind::Ollama, None).await;
        assert!(matches!(p1, OllamaProbe::Unreachable));
        invalidate_ollama_probe(&url);
        let p2 = probe_backend(&url, BackendKind::Ollama, None).await;
        assert!(matches!(p2, OllamaProbe::Unreachable));
    }

    // ── OpenAI-compat protocol (task 437) ─────────────────────────────────

    #[test]
    fn backend_kind_defaults_to_ollama_and_rejects_typos() {
        // GIVEN old configs with no kind key, THEN Ollama (back-compat):
        assert_eq!(BackendKind::parse(None).unwrap(), BackendKind::Ollama);
        assert_eq!(
            BackendKind::parse(Some("ollama")).unwrap(),
            BackendKind::Ollama
        );
        assert_eq!(
            BackendKind::parse(Some(" OpenAI ")).unwrap(),
            BackendKind::OpenAi
        );
        // A typo must error, never silently speak the wrong protocol:
        assert!(BackendKind::parse(Some("llama.cpp")).is_err());
    }

    #[test]
    fn openai_sse_line_parses_content_usage_and_done() {
        let ev =
            parse_openai_sse_line(r#"data: {"choices":[{"delta":{"content":"Hel"}}]}"#).unwrap();
        assert_eq!(ev.content, "Hel");
        assert!(!ev.done);
        let ev = parse_openai_sse_line(
            r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3}}"#,
        )
        .unwrap();
        assert_eq!(ev.usage.unwrap()["prompt_tokens"], 10);
        assert!(parse_openai_sse_line("data: [DONE]").unwrap().done);
        assert!(parse_openai_sse_line(": keep-alive comment").is_none());
        assert!(parse_openai_sse_line("").is_none());
    }

    #[test]
    fn openai_message_normalizes_null_content_and_string_arguments() {
        // GIVEN an OpenAI tool-call message (null content, string args):
        let raw = json!({"choices":[{"message":{"role":"assistant","content":null,
            "tool_calls":[{"id":"call_1","type":"function",
            "function":{"name":"read_log","arguments":"{\"log_file\":\"x.md\"}"}}]}}],
            "usage":{"prompt_tokens":5,"completion_tokens":2}});
        // WHEN normalised, THEN internal shape with arguments preserved:
        let out = normalize_openai_response(&raw);
        assert_eq!(out["message"]["content"], "");
        assert_eq!(
            out["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"log_file\":\"x.md\"}"
        );
        assert_eq!(out["usage"]["prompt_tokens"], 5);
        // Execution parses the string back into an object:
        let args = tool_arguments_value(&out["message"]["tool_calls"][0]["function"]["arguments"]);
        assert_eq!(args["log_file"], "x.md");
        // Echoing history keeps arguments a string on the wire:
        let wire = messages_for_openai(&[out["message"].clone()]);
        assert!(wire[0]["tool_calls"][0]["function"]["arguments"].is_string());
        assert_eq!(wire[0]["tool_calls"][0]["type"], "function");
    }

    fn assistant_calls(ids: &[&str]) -> Value {
        json!({"role":"assistant","content":"","tool_calls": ids.iter().map(|id| json!({"id":id,"type":"function","function":{"name":"run_shell","arguments":"{}"}})).collect::<Vec<_>>()})
    }

    #[test]
    fn repair_round_cap_orphan_gets_synthetic_result_before_user() {
        // Task 505.7 live shape: grace round pushed a user stop message
        // after unexecuted calls; backend answered HTTP 400.
        let history = vec![
            json!({"role":"user","content":"fix it"}),
            assistant_calls(&["call_1"]),
            json!({"role":"user","content":"Stop calling tools."}),
        ];
        let wire = messages_for_openai(&history);
        assert_eq!(wire.len(), 4);
        assert_eq!(wire[2]["role"], "tool");
        assert_eq!(wire[2]["tool_call_id"], "call_1");
        assert_eq!(wire[3]["role"], "user");
    }

    #[test]
    fn repair_partial_multi_call_fills_only_missing() {
        let history = vec![
            assistant_calls(&["call_1", "call_2", "call_3"]),
            json!({"role":"tool","tool_call_id":"call_2","content":"real result"}),
            json!({"role":"user","content":"next"}),
        ];
        let out = repair_tool_call_history(&history);
        let ids: Vec<&str> = out[1..4]
            .iter()
            .map(|m| m["tool_call_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["call_2", "call_1", "call_3"]);
        assert_eq!(out[1]["content"], "real result");
        assert_eq!(out[4]["role"], "user");
    }

    #[test]
    fn repair_compressor_drop_stray_result_removed_wellformed_untouched() {
        // Compressor summarized the assistant call away, result remains:
        let stray = vec![
            json!({"role":"system","content":"summary"}),
            json!({"role":"tool","tool_call_id":"call_9","content":"evidence"}),
            json!({"role":"user","content":"continue"}),
        ];
        let out = repair_tool_call_history(&stray);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|m| m["role"] != "tool"));
        // Well-formed history is byte-identical:
        let good = vec![
            json!({"role":"user","content":"hi"}),
            assistant_calls(&["call_1"]),
            json!({"role":"tool","tool_call_id":"call_1","content":"ok"}),
            json!({"role":"assistant","content":"done"}),
        ];
        assert_eq!(repair_tool_call_history(&good), good);
    }

    #[test]
    fn openai_model_list_parses_data_ids() {
        let body = json!({"data":[{"id":"gemma-4-26b"},{"id":"other"}]});
        assert_eq!(
            parse_model_list(&body, BackendKind::OpenAi),
            vec!["gemma-4-26b".to_string(), "other".to_string()]
        );
    }

    #[tokio::test]
    async fn openai_probe_hits_v1_models_with_bearer_auth() {
        ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("GET", "/v1/models")
            .match_header("authorization", "Bearer test-key")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":[{"id":"gemma-4-26b"}]}"#)
            .expect(1)
            .create_async()
            .await;
        let models =
            fetch_available_models_for(&server.url(), BackendKind::OpenAi, Some("test-key"))
                .await
                .unwrap();
        assert_eq!(models, vec!["gemma-4-26b".to_string()]);
        m.assert_async().await;
    }

    #[tokio::test]
    async fn openai_streaming_reassembles_tool_call_deltas() {
        ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        // SSE: content token, tool-call delta fragments split mid-JSON,
        // final usage chunk, [DONE].
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"checking\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_9\",\"function\":{\"name\":\"read_log\",\"arguments\":\"{\\\"log_\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"file\\\":\\\"x.md\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n"
        );
        let m = server
            .mock("GET", "/stream")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(body)
            .expect(1)
            .create_async()
            .await;
        let resp = probe_client()
            .get(format!("{}/stream", server.url()))
            .send()
            .await
            .unwrap();
        let tokens = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tokens_cb = tokens.clone();
        let parsed = read_openai_streaming_response(
            resp,
            Some(std::sync::Arc::new(move |t: String| {
                tokens_cb.lock().unwrap().push(t)
            })),
        )
        .await
        .unwrap();
        assert_eq!(parsed["message"]["content"], "checking");
        assert_eq!(tokens.lock().unwrap().concat(), "checking");
        let call = &parsed["message"]["tool_calls"][0];
        assert_eq!(call["id"], "call_9");
        assert_eq!(call["function"]["name"], "read_log");
        assert_eq!(
            tool_arguments_value(&call["function"]["arguments"])["log_file"],
            "x.md"
        );
        assert_eq!(parsed["usage"]["completion_tokens"], 4);
        m.assert_async().await;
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
    fn test_execute_tool_send_email_blocked_by_constitution_gate() {
        // Task 510: unapproved model dispatch of send_email fails
        // closed at the constitution gate — no SMTP, no outbox.
        let args = json!({
            "to": "test@example.com",
            "subject": "Test",
            "body": "Hello"
        });
        let result = tools::execute_tool("send_email", args);
        assert!(
            result.starts_with("Blocked by constitution gate:"),
            "Expected constitution block, got: {}",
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

    /// Ollama-backed LLM client.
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
            // An LLM call with no Ollama configured used to die on
            // `.expect("No Ollama backends configured")` instead of
            // reporting the misconfiguration.
            let backend = self
                .router
                .default()
                .ok_or_else(|| anyhow::anyhow!("No Ollama backends configured"))?;

            let model = backend.model.clone();
            // Task 437: generate() on an OpenAI-compat backend maps to a
            // single-user-message chat completion (no /api/generate there).
            let (url, body) = match backend.kind {
                super::BackendKind::Ollama => (
                    format!("{}/api/generate", backend.url),
                    serde_json::json!({
                        "model": model,
                        "prompt": prompt,
                        "stream": false,
                        "keep_alive": super::OLLAMA_KEEP_ALIVE
                    }),
                ),
                super::BackendKind::OpenAi => (
                    format!("{}/v1/chat/completions", backend.url),
                    serde_json::json!({
                        "model": model,
                        "messages": [{"role": "user", "content": prompt}],
                        "stream": false
                    }),
                ),
            };

            let response = super::apply_auth(
                self.client.post(url).json(&body),
                backend.api_key.as_deref(),
            )
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{} request failed: {}", backend.kind.label(), e))?;
            if !response.status().is_success() {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                anyhow::bail!(
                    "{} returned HTTP {}: {}",
                    backend.kind.label(),
                    status,
                    text
                );
            }

            let json: Value = response.json().await.map_err(|e| {
                anyhow::anyhow!("Failed to parse {} response: {}", backend.kind.label(), e)
            })?;

            let result = match backend.kind {
                super::BackendKind::Ollama => json["response"].as_str().unwrap_or("").to_string(),
                super::BackendKind::OpenAi => json["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
            };
            Ok(result)
        }
    }

    #[async_trait]
    impl LlmInterface for OllamaLlm {
        async fn call(
            &self,
            _model: &str,
            prompt: &str,
            _params: &Value,
        ) -> crate::node_result::NodeResult {
            match self.call_ollama(prompt).await {
                Ok(response) => crate::node_result::NodeResult::Text(response),
                Err(e) => crate::node_result::NodeResult::Error(format!("LLM call failed: {}", e)),
            }
        }

        async fn summarize(&self, text: &str) -> crate::node_result::NodeResult {
            let prompt = format!("Summarize the following text concisely:\n\n{}", text);
            match self.call_ollama(&prompt).await {
                Ok(summary) => crate::node_result::NodeResult::Text(summary),
                Err(e) => crate::node_result::NodeResult::Error(format!("Summarize failed: {}", e)),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::OllamaLlm;
        use super::OllamaRouter;
        use std::sync::Arc;

        #[tokio::test]
        async fn no_backends_configured_returns_error_not_panic() {
            // Task 405 (M15): an LLM call with no Ollama configured
            // used to die on `.expect("No Ollama backends configured")`.
            // It must report the misconfiguration as an error instead.
            super::super::ensure_crypto_provider();
            let llm = OllamaLlm::new(Arc::new(OllamaRouter::new()));
            let err = llm
                .call_ollama("feedback")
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
            // Ollama endpoint fails instead of stalling an LLM call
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
                llm.call_ollama("feedback"),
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
                llm.call_ollama("feedback"),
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
        // 43 since report_file/report_collect (task 511); 41 was fetch_ref (503).
        assert!(
            (20..=43).contains(&arr.len()),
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
