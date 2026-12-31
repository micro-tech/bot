//! Gemini LLM handler for Helix
//!
//! Provides an async, bus-integrated handler for Google Gemini API calls.
//! Built for reliability on unstable connections (e.g. Starlink) with
//! configurable timeouts and exponential back-off retries.

use crate::bus::{Bus, Message};
use log::{error, info, warn};
use reqwest::Client;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

// ── tunables ──────────────────────────────────────────────────────────────────

const CONNECT_TIMEOUT_SECS: u64 = 10;
const REQUEST_TIMEOUT_SECS: u64 = 60;
// Retry policy now lives in the shared helper (`crate::io::retry`):
// up to 5 attempts, jittered exponential backoff 2 s -> 60 s cap.
// (The old per-handler MAX_RETRIES / RETRY_DELAY_MS are gone with the
// outer retry loop — see H4, task 373.)

// ── Gemini API endpoint ───────────────────────────────────────────────────────

const GEMINI_MODEL_DEFAULT: &str = "gemini-3.6-flash";
const GEMINI_URL_BASE: &str = "https://generativelanguage.googleapis.com/v1beta/models";

// ── helpers ───────────────────────────────────────────────────────────────────

fn build_client() -> Client {
    // reqwest 0.13 with `rustls-no-provider` bundles Mozilla's root CA store
    // automatically, so no manual cert loading is needed.  The global ring
    // crypto provider is installed once at startup in main.rs.
    Client::builder()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .expect("Failed to build Gemini reqwest client")
}

/// Task 498 (audit M3): process-wide shared client. The old code built
/// a fresh client per bus message / sub-agent call, paying a new TLS
/// handshake to Google with no connection reuse. `Client` clones share
/// the pool, so callers keep owning a handle.
fn shared_client() -> Client {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(build_client).clone()
}

fn publish_error(bus: &Arc<Bus>, msg: &str) {
    let _ = bus.publish(Message {
        to: "web_interface".to_string(),
        from: "gemini".to_string(),
        data: json!({"type": "error", "msg": msg}).to_string(),
        timestamp: now_ms(),
    });
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ── public bus-facing entry point ─────────────────────────────────────────────

/// Called by the Gemini bus-subscriber loop in `main.rs`.
///
/// `model` is resolved by `main.rs` in priority order:
///   1. `GEMINI_MODEL` env var (set in `.env`)
///   2. `[gemini] model` in `config.toml`
///   3. Built-in default (`gemini-2.0-flash`)
///
/// Reads `GEMINI_API_KEY` from the environment, extracts the `"prompt"` field
/// from `message.data` (falls back to the raw string), calls the Gemini REST
/// API with timeout + retry, and publishes the reply to `"web_interface"`.
/// H12 (task 386): prompt preview for the listener log line. The old inline
/// `&prompt[..prompt.len().min(120)]` panicked when byte 120 landed inside a
/// multi-byte char — and a panic in `handle_gemini_bus_message` kills the
/// Gemini listener for good. `truncate_str` backs off to a char boundary.
fn prompt_preview(prompt: &str) -> &str {
    crate::utils::truncate_str(prompt, 120)
}

pub async fn handle_gemini_bus_message(message: Message, bus: &Arc<Bus>, model: &str) {
    // ── 1. read API key ───────────────────────────────────────────────────────
    let api_key = match std::env::var("GEMINI_API_KEY") {
        Ok(k) if !k.is_empty() => k,
        _ => {
            let err = "GEMINI_API_KEY environment variable is not set or empty";
            error!("{}", err);
            publish_error(bus, err);
            return;
        }
    };

    // ── 2. extract prompt ─────────────────────────────────────────────────────
    let prompt: String = serde_json::from_str::<Value>(&message.data)
        .ok()
        .and_then(|v| v["prompt"].as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| message.data.clone());

    let correlation_id: u64 = serde_json::from_str::<Value>(&message.data)
        .ok()
        .and_then(|v| v["correlation_id"].as_u64())
        .unwrap_or(0);

    info!(
        "Gemini <- from='{}' prompt='{}'",
        message.from,
        prompt_preview(&prompt)
    );

    // ── 3. single attempt ─────────────────────────────────────────────────────
    // H4 (task 373): no outer retry around the whole tool loop. Transient
    // HTTP failures are retried per-round INSIDE call_gemini_tools (task
    // 373), so a failure in round 3 no longer replays rounds 1-2. Retrying
    // the whole loop here would duplicate tool side effects and re-bill.
    // A failure that escapes the inner retry is final for this turn.
    let client = shared_client();
    // Task 330 (C1): the API key goes in the `x-goog-api-key` header,
    // never in the URL — a `?key=` query string lands the key in logs,
    // proxies, and error reports.
    let url = format!("{}/{}:generateContent", GEMINI_URL_BASE, model);

    // Task 221: agentic tool loop (function calling) instead of the old
    // single-shot call — this is what lets the commander delegate.
    match call_gemini_tools(&client, &url, &api_key, &prompt, bus).await {
        Ok((response, stats)) => {
            info!("Gemini replied -- {} chars", response.len());

            // Task 223: record the completed turn for conversation history.
            crate::chat_history::record_turn(&prompt, &response);

            // Forward ONLY to CPU as llm_response (single source of truth)
            if correlation_id != 0 {
                let _ = bus.publish(Message {
                    to: "cpu".to_string(),
                    from: "gemini".to_string(),
                    data: json!({
                        "type": "llm_response",
                        "correlation_id": correlation_id,
                        "msg": response,
                        "stats": stats,
                    })
                    .to_string(),
                    timestamp: now_ms(),
                });
            }

            // REMOVED: direct publish to web_interface to avoid duplicate replies.
            // The CPU forwarder in main.rs will convert llm_response → llm_output.
        }
        Err(e) => {
            let last_err = e.to_string();
            warn!("Gemini turn failed: {}", last_err);
            let err = format!("Gemini failed: {}", last_err);
            error!("{}", err);
            // Task 223: keep the failed turn so "try again" still resolves against
            // the original request.
            crate::chat_history::record_turn(&prompt, "");
            publish_error(bus, &err);
        }
    }
}

// ── HTTP call ─────────────────────────────────────────────────────────────────

async fn call_gemini(
    client: &Client,
    url: &str,
    api_key: &str,
    prompt: &str,
    system_override: Option<&str>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // Task 215/233: system instruction. An explicit override (e.g. a
    // sub-agent's composed persona+job) wins; otherwise the commander's
    // composed text applies when commander mode is on.
    let system_text: Option<String> = system_override
        .map(|s| s.to_string())
        .or_else(crate::persona::composed_commander_text);
    let mut body = json!({
        "contents": [{"parts": [{"text": prompt}]}]
    });
    if let Some(text) = system_text {
        body["system_instruction"] = json!({
            "parts": [{"text": text}]
        });
    }

    // H3 (task 372): retry this single-shot call with the shared backoff,
    // so a Starlink drop does not fail a sub-agent turn outright. 429/503/
    // 5xx retry (honouring Retry-After); other 4xx fail fast. The body
    // parse below stays outside the retry — a parse error is deterministic.
    let policy = crate::io::retry::RetryPolicy::default();
    let client_owned: reqwest::Client = (*client).clone();
    let resp = crate::io::retry::retry_with_backoff(&policy, |attempt| {
        let client = client_owned.clone();
        let url = url.to_string();
        let api_key = api_key.to_string();
        let body = body.clone();
        async move {
            match client
                .post(url)
                .header("x-goog-api-key", api_key)
                .json(&body)
                .send()
                .await
            {
                Err(e) => {
                    let retryable = crate::io::retry::is_retryable_reqwest_error(&e);
                    let mapped = map_reqwest_err(e);
                    if retryable {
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
                            source: format!("Gemini returned HTTP {}", status).into(),
                            delay,
                        })
                    } else {
                        // Fatal: read the body so the error is diagnosable.
                        let body_text = resp.text().await.unwrap_or_default();
                        Err(crate::io::retry::RetryError::Fatal(
                            format!("Gemini returned HTTP {}: {}", status, body_text).into(),
                        ))
                    }
                }
            }
        }
    })
    .await?;

    let parsed: Value = resp.json().await.map_err(|e| {
        let e: Box<dyn std::error::Error + Send + Sync> =
            format!("failed to parse Gemini JSON response: {}", e).into();
        e
    })?;

    // Task 236: meter real tokens from usageMetadata (estimate fallback).
    if let Some(usage) = crate::router::spend::parse_gemini_usage(&parsed) {
        crate::router::spend::note_api_usage(&crate::router::LLMBackend::Gemini, usage);
    } else {
        crate::router::note_api_call(&crate::router::LLMBackend::Gemini);
    }

    gemini_response_text(&parsed)
}

/// Extract text from ALL candidate parts (thought parts excluded).
/// Old code read only parts[0].text: a thought/function part first meant
/// a spurious "empty text field" even when later parts carried text.
/// Empty now reports finishReason / promptFeedback blockReason.
pub(crate) fn gemini_response_text(
    parsed: &Value,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let parts = &parsed["candidates"][0]["content"]["parts"];
    let text: String = parts
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|p| p.get("thought").and_then(|t| t.as_bool()) != Some(true))
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect()
        })
        .unwrap_or_default();
    if !text.trim().is_empty() {
        return Ok(text);
    }
    let finish = parsed["candidates"][0]["finishReason"]
        .as_str()
        .unwrap_or("none");
    let block = parsed["promptFeedback"]["blockReason"]
        .as_str()
        .unwrap_or("none");
    Err(
        format!("Gemini returned an empty text field (finishReason={finish} blockReason={block})")
            .into(),
    )
}

// ── Tool-calling loop (task 221) ─────────────────────────────────────────────

/// Max tool rounds per chat turn (same guardrail style as the Ollama loop).
const MAX_GEMINI_TOOL_ROUNDS: usize = 10;
/// Max chars of a tool result fed back to the model / shown in the UI preview.
const MAX_GEMINI_TOOL_RESULT_CHARS: usize = 8_000;

/// Convert the shared tool definitions (Ollama/OpenAI shape) into Gemini
/// `functionDeclarations`. Task 221.1.
///
/// MCP servers hand us full JSON Schema (schemars output) as `parameters`,
/// but Gemini's API only accepts its restricted subset and 400s otherwise
/// (seen 2026-10-10: `Unknown name "$schema"`, and `"type"` as a list:
/// "Proto field is not repeating"). Every schema is sanitized on the way in.
fn gemini_function_declarations() -> Value {
    let defs = crate::tools::commander_tool_definitions();
    let decls: Vec<Value> = defs
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|d| {
            let f = d.get("function")?;
            let name = f.get("name")?.as_str()?;
            if name.is_empty() {
                return None;
            }
            let mut decl = json!({
                "name": name,
                "description": f.get("description")?.as_str().unwrap_or(""),
            });
            if let Some(params) = f.get("parameters") {
                let mut sanitized = params.clone();
                sanitize_gemini_schema(&mut sanitized);
                decl["parameters"] = sanitized;
            }
            Some(decl)
        })
        .collect();
    json!(decls)
}

/// Sanitize one JSON Schema into the subset Gemini's `functionDeclarations`
/// accept. Recurses through `properties` / `items` / union combinators.
fn sanitize_gemini_schema(schema: &mut Value) {
    let obj = match schema.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    // Gemini has no `$schema` / `$id` fields.
    obj.remove("$schema");
    obj.remove("$id");
    // Gemini rejects `additionalProperties` in function declarations
    // (400: Unknown name "additionalProperties"). MCP servers (schemars)
    // emit it on every object schema, so strip it here — the recursion
    // below covers nested schemas too.
    obj.remove("additionalProperties");
    // schemars `Option<T>` pattern: `anyOf: [{...}, {"type": "null"}]`
    // → inner schema + `nullable: true` (the OpenAPI way).
    if let Some(any_of) = obj.get("anyOf").and_then(|v| v.as_array()).cloned()
        && any_of.len() == 2
        && let Some(null_idx) = any_of
            .iter()
            .position(|v| v.get("type").and_then(|t| t.as_str()) == Some("null"))
    {
        let mut inner = any_of[1 - null_idx].clone();
        sanitize_gemini_schema(&mut inner);
        if let Some(inner_obj) = inner.as_object_mut() {
            inner_obj.insert("nullable".to_string(), Value::Bool(true));
        }
        *schema = inner;
        return;
    }
    // `"type": ["string", "null"]` → `"type": "string", "nullable": true`.
    // A bare union without null keeps its first entry.
    if let Some(types) = obj.get("type").and_then(|v| v.as_array()).cloned() {
        let names: Vec<&str> = types.iter().filter_map(|t| t.as_str()).collect();
        let nullable = names.contains(&"null");
        if let Some(first) = names.iter().find(|t| **t != "null").or(names.first()) {
            obj.insert("type".to_string(), Value::String(first.to_string()));
            if nullable {
                obj.insert("nullable".to_string(), Value::Bool(true));
            }
        }
    }
    // Recurse into subschemas.
    if let Some(props) = obj.get_mut("properties").and_then(|v| v.as_object_mut()) {
        for v in props.values_mut() {
            sanitize_gemini_schema(v);
        }
    }
    if let Some(items) = obj.get_mut("items") {
        sanitize_gemini_schema(items);
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(arr) = obj.get_mut(key).and_then(|v| v.as_array_mut()) {
            for v in arr.iter_mut() {
                sanitize_gemini_schema(v);
            }
        }
    }
}

/// Extract (name, args) pairs from a Gemini response's `parts` array.
fn gemini_function_calls(parts: &Value) -> Vec<(String, Value)> {
    parts
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| {
            let fc = p.get("functionCall")?;
            let name = fc.get("name")?.as_str()?.to_string();
            let args = fc.get("args").cloned().unwrap_or(json!({}));
            Some((name, if args.is_object() { args } else { json!({}) }))
        })
        .collect()
}

/// Concatenate the text parts of a Gemini response.
fn gemini_text_parts(parts: &Value) -> String {
    parts
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.get("thought").and_then(|t| t.as_bool()) != Some(true))
        .filter_map(|p| p.get("text")?.as_str().map(|s| s.to_string()))
        .collect::<Vec<_>>()
        .join("")
}

/// Agentic tool-calling loop for the Gemini backend (task 221).
///
/// Mirrors the Ollama backend's loop: declare the tools, execute any
/// `functionCall` parts locally, send `functionResponse` parts back, repeat
/// until the model returns plain text. Every invocation publishes
/// `{type:"tool_call"}` on the bus — the same contract the web UI's
/// delegation cards render, so the commander pattern works on Gemini too.
async fn call_gemini_tools(
    client: &Client,
    url: &str,
    api_key: &str,
    prompt: &str,
    bus: &Arc<Bus>,
) -> Result<
    (String, Option<crate::router::spend::ReplyStats>),
    Box<dyn std::error::Error + Send + Sync>,
> {
    // Task 223: conversation history as proper user/model turns, so
    // follow-ups ("try again") resolve against prior turns. History is
    // always clean pairs (failed turns carry a marker), which satisfies
    // Gemini's user/model role alternation. The in-flight turn is recorded
    // only after its reply, so it never appears here twice.
    let mut contents: Vec<Value> = Vec::new();
    for turn in crate::chat_history::recent_turns() {
        // Task 503: a local turn may have left LocalOnly tool-ref
        // previews in history; redact before anything reaches cloud.
        contents.push(json!({"role": "user", "parts": [{"text": crate::tool_refs::redact_local_only_envelopes(&turn.user)}]}));
        contents.push(json!({"role": "model", "parts": [{"text": crate::tool_refs::redact_local_only_envelopes(&turn.assistant)}]}));
    }
    contents.push(json!({"role": "user", "parts": [{"text": prompt}]}));
    // Task 490: context compressor over the initial text history (tool
    // rounds append function parts later and are not rewritten). Convert
    // to the shared message shape, compress at the Gemini model's
    // compress_at threshold, convert back preserving user/model
    // alternation (summary becomes a user turn + model acknowledgement).
    {
        let model = std::env::var("GEMINI_MODEL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| GEMINI_MODEL_DEFAULT.to_string());
        let mut messages: Vec<Value> = contents
            .iter()
            .map(|c| {
                let role = if c["role"] == "model" {
                    "assistant"
                } else {
                    "user"
                };
                let text = c["parts"][0]["text"].as_str().unwrap_or("");
                json!({"role": role, "content": text})
            })
            .collect();
        if crate::context_compressor::compress_messages(
            &mut messages,
            crate::context_compressor::settings_for_model(&model),
        )
        .is_some()
        {
            let mut rebuilt: Vec<Value> = Vec::new();
            for m in &messages {
                match m["role"].as_str().unwrap_or("user") {
                    "system" => {
                        rebuilt.push(json!({"role": "user", "parts": [{"text": m["content"]}]}));
                        rebuilt.push(
                            json!({"role": "model", "parts": [{"text": "Understood — earlier context noted."}]}),
                        );
                    }
                    "assistant" => {
                        rebuilt.push(json!({"role": "model", "parts": [{"text": m["content"]}]}))
                    }
                    _ => rebuilt.push(json!({"role": "user", "parts": [{"text": m["content"]}]})),
                }
            }
            contents = rebuilt;
        }
    }
    let mut rounds = 0usize;
    let started = std::time::Instant::now();
    let mut total_usage = crate::router::spend::TokenUsage::default();
    let mut empty_nudged = false;
    // Task 497: declarations + system text built once per turn, not
    // rebuilt/recomposed inside every tool round.
    let declarations = gemini_function_declarations();
    let system_text = crate::persona::composed_commander_text();

    loop {
        let mut body = json!({
            "contents": contents,
            "tools": [{"functionDeclarations": declarations.clone()}],
        });
        if let Some(text) = &system_text {
            body["system_instruction"] = json!({
                "parts": [{"text": text}]
            });
        }

        // H4 (task 373): retry THIS round's HTTP call inside the loop,
        // not the loop as a whole. A failure in round 3 used to replay
        // rounds 1-2 (duplicating tool side effects and re-billing);
        // now only the failed HTTP call is retried, with the shared
        // backoff (H3, task 372). 429/503/5xx retry (honouring
        // Retry-After); other 4xx fail fast.
        let policy = crate::io::retry::RetryPolicy::default();
        let client_owned: reqwest::Client = (*client).clone();
        let resp = crate::io::retry::retry_with_backoff(&policy, |attempt| {
            let client = client_owned.clone();
            let url = url.to_string();
            let api_key = api_key.to_string();
            let body = body.clone();
            async move {
                match client
                    .post(url)
                    .header("x-goog-api-key", api_key)
                    .json(&body)
                    .send()
                    .await
                {
                    Err(e) => {
                        let retryable = crate::io::retry::is_retryable_reqwest_error(&e);
                        let mapped = map_reqwest_err(e);
                        if retryable {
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
                                source: format!("Gemini returned HTTP {}", status).into(),
                                delay,
                            })
                        } else {
                            // Fatal: read the body so the error is diagnosable.
                            let body_text = resp.text().await.unwrap_or_default();
                            Err(crate::io::retry::RetryError::Fatal(
                                format!("Gemini returned HTTP {}: {}", status, body_text).into(),
                            ))
                        }
                    }
                }
            }
        })
        .await?;

        let parsed: Value = resp.json().await.map_err(|e| {
            let e: Box<dyn std::error::Error + Send + Sync> =
                format!("failed to parse Gemini JSON response: {}", e).into();
            e
        })?;
        // Each generateContent round is billable — feed the spend cap (task 217).
        // Task 236: real token metering from usageMetadata; estimate fallback
        // when the backend omits it.
        if let Some(usage) = crate::router::spend::parse_gemini_usage(&parsed) {
            total_usage.prompt_tokens += usage.prompt_tokens;
            total_usage.completion_tokens += usage.completion_tokens;
            crate::router::spend::note_api_usage(&crate::router::LLMBackend::Gemini, usage);
        } else {
            crate::router::note_api_call(&crate::router::LLMBackend::Gemini);
        }

        let parts = &parsed["candidates"][0]["content"]["parts"];
        let calls = gemini_function_calls(parts);
        if calls.is_empty() {
            let text = gemini_text_parts(parts);
            if text.trim().is_empty() {
                if !empty_nudged {
                    empty_nudged = true;
                    warn!("Gemini empty reply, nudging once");
                    contents.push(json!({"role":"user","parts":[{"text":"Your last reply was empty. Reply with text now: your final answer, or a function call if you still need a tool."}]}));
                    continue;
                }
                return Err(gemini_response_text(&parsed).unwrap_err());
            }
            let stats = crate::router::spend::reply_stats(total_usage, started.elapsed(), None);
            return Ok((text, stats));
        }

        rounds += 1;
        if rounds > MAX_GEMINI_TOOL_ROUNDS {
            return Err("Gemini tool-call loop exceeded safety limit".into());
        }

        // Keep the model's functionCall content in the history, then append
        // our functionResponse parts (role "user" per the Gemini API).
        contents.push(json!({"role": "model", "parts": parts.clone()}));
        let mut response_parts = Vec::with_capacity(calls.len());
        for (name, args) in &calls {
            // H6 (task 383): dynamic (model-chosen) tool names can be
            // `spawn_subagent` / `browser` / `mcp__*`, which need a worker
            // context via their own `block_in_place`, so `spawn_blocking`
            // would panic — `block_in_place` is the sanctioned mechanism
            // and lets the runtime grow a replacement worker.
            let name_owned = name.clone();
            let args_owned = args.clone();
            let result = tokio::task::block_in_place(|| {
                // Task 503: cloud context — LocalOnly refs neither
                // preview nor fetch here.
                crate::tool_refs::with_context(
                    crate::tool_refs::ToolContext::commander(crate::tool_refs::BackendClass::Cloud),
                    || crate::tools::execute(&name_owned, &args_owned),
                )
            });
            if result.starts_with("Error") || result.starts_with("Unknown tool") {
                // Task 265 (secrets): the error string can echo tool
                // input; log its length, not its content. The agent
                // sees the full text in its own context.
                warn!(
                    "Tool '{}' execution reported error ({} chars)",
                    name,
                    result.len()
                );
            }
            info!("Gemini tool called: '{}' → {} chars", name, result.len());

            // Same publish contract as the Ollama path — the UI renders it.
            let _ = bus.publish(Message {
                to: "web_interface".to_string(),
                from: "tool_executor".to_string(),
                data: json!({
                    "type": "tool_call",
                    "tool": name,
                    "args": args,
                    "result_preview": crate::utils::truncate_str(&result, 200),
                })
                .to_string(),
                timestamp: now_ms(),
            });

            // Task 335/338: same artifact hook as the Ollama loop, so the
            // card renders whichever backend answered the turn.
            crate::io::ollama::tools::publish_artifact_if_saved(bus, "gemini", name, args, &result);

            response_parts.push(json!({
                "functionResponse": {
                    "name": name,
                    "response": {
                        "result": crate::utils::truncate_str(&result, MAX_GEMINI_TOOL_RESULT_CHARS),
                    },
                }
            }));
        }
        contents.push(json!({"role": "user", "parts": response_parts}));
    }
}

/// Shared reqwest error diagnosis (connection-phase errors need the TLS/DNS/
/// refused distinction; everything else is a plain network error).
fn map_reqwest_err(e: reqwest::Error) -> Box<dyn std::error::Error + Send + Sync> {
    if e.is_timeout() {
        format!("request timed out after {}s: {}", REQUEST_TIMEOUT_SECS, e).into()
    } else if e.is_connect() {
        // reqwest's is_connect() fires for TCP refused, DNS failures AND TLS
        // certificate errors — all occurring in the connection phase.
        // Inspect the error text so the user sees a precise diagnosis
        // instead of a generic "DNS failure" when it is actually a TLS error.
        let detail = e.to_string().to_lowercase();
        if detail.contains("certificate")
            || detail.contains("unknownissuer")
            || detail.contains("invalidcertificate")
            || detail.contains("handshake")
            || detail.contains("tls")
            || detail.contains("ssl")
        {
            format!("TLS/certificate error: {}", e).into()
        } else if detail.contains("dns") || detail.contains("resolve") || detail.contains("lookup")
        {
            format!("DNS resolution failed: {}", e).into()
        } else {
            format!("connection refused / network error: {}", e).into()
        }
    } else {
        format!("network error: {}", e).into()
    }
}

// ── crate-internal direct call (task 214: spawn_subagent) ───────────────────────

/// Direct async Gemini prompt call for the sub-agent runner.
///
/// Reads `GEMINI_API_KEY` / `GEMINI_MODEL` from the environment, same as the
/// bus path. Single-shot (no tool loop) — the sub-agent gets one strong answer.
/// Task 233: `system` carries the composed persona+job block when a role
/// persona file exists; None keeps the legacy prompt-only behavior.
pub(crate) async fn call_gemini_direct(
    prompt: &str,
    system: Option<&str>,
) -> Result<String, String> {
    let api_key = std::env::var("GEMINI_API_KEY").unwrap_or_default();
    if api_key.is_empty() {
        return Err("GEMINI_API_KEY is not set — cannot run a sub-agent on Gemini.                     Set it in the environment or .env, or pick a local backend."
            .to_string());
    }
    let model = std::env::var("GEMINI_MODEL")
        .ok()
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| GEMINI_MODEL_DEFAULT.to_string());
    // Task 330 (C1): key in the `x-goog-api-key` header, never in the URL.
    let url = format!("{}/{}:generateContent", GEMINI_URL_BASE, model);
    let client = shared_client();
    // Count the spend BEFORE the call so a hung request still records intent;
    // the hook is cheap and idempotent per call.
    // (Task 236: call_gemini now meters real tokens internally, so no
    // separate note_api_call here — that would double-count.)
    let mut out = call_gemini(&client, &url, &api_key, prompt, system).await;
    if let Err(e) = &out
        && e.to_string().contains("empty text field")
    {
        warn!("Gemini direct empty reply, retrying once with nudge");
        let nudged = format!(
            "{prompt}\n\nReply with text now. If you cannot use tools, say so plainly and give your best answer from what you have."
        );
        out = call_gemini(&client, &url, &api_key, &nudged, system).await;
    }
    match out {
        Ok(text) => Ok(text),
        Err(e) => Err(e.to_string()),
    }
}

// ── legacy sync helper (kept for tests / backward-compat) ────────────────────

/// Synchronous wrapper — kept for existing unit tests.
/// For production use, prefer `handle_gemini_bus_message`.
pub fn call_gemini_sync(prompt: &str) -> Result<String, Box<dyn std::error::Error>> {
    let api_key = std::env::var("GEMINI_API_KEY").unwrap_or_default();
    if api_key.is_empty() {
        return Err("GEMINI_API_KEY not set".into());
    }
    let rt = tokio::runtime::Runtime::new()?;
    let client = shared_client();
    // sync wrapper always reads GEMINI_MODEL env var, falls back to built-in default
    let resolved_model = std::env::var("GEMINI_MODEL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| GEMINI_MODEL_DEFAULT.to_string());
    // Task 330 (C1): key in the `x-goog-api-key` header, never in the URL.
    let url = format!("{}/{}:generateContent", GEMINI_URL_BASE, resolved_model);
    rt.block_on(call_gemini(&client, &url, &api_key, prompt, None))
        .map_err(|e| e.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// H12 (task 386): the listener log line used to slice
    /// `&prompt[..prompt.len().min(120)]`, which panics when byte 120 lands
    /// inside a multi-byte char. A panic there kills the Gemini listener.
    #[test]
    fn prompt_preview_never_panics_on_non_ascii() {
        // GIVEN a prompt whose byte 120 is inside a 3-byte em-dash (one
        // ASCII byte, then dashes starting at byte 1: dash #40 spans
        // bytes 118..121, so a byte-index slice at 120 would panic):
        let prompt = format!("x{}", "—".repeat(50));
        assert_eq!(prompt.len(), 151);
        assert!(!prompt.is_char_boundary(120));
        // WHEN we preview it:
        let preview = prompt_preview(&prompt);
        // THEN it backs off to the previous char boundary (118):
        assert_eq!(preview.len(), 118);
        assert_eq!(preview, format!("x{}", "—".repeat(39)));
    }

    #[test]
    fn test_call_gemini_sync_no_key() {
        // Without a real API key this should return an Err, not panic.
        // M23: take the shared env lock — removing GEMINI_API_KEY while
        // another test reads it is a data race under edition 2024.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        unsafe { std::env::remove_var("GEMINI_API_KEY") };
        let result = call_gemini_sync("hello");
        assert!(
            result.is_err(),
            "Expected Err when GEMINI_API_KEY is not set"
        );
    }

    #[tokio::test]
    // M23: the shared env lock is a std MutexGuard held across the await
    // below, on purpose — the handler reads GEMINI_API_KEY inside the
    // awaited call, so the guard must cover it or another test could set
    // the key mid-call. Safe: the lock is test-only, the awaited call
    // fails fast with no key (no network, no lock re-entry), and no other
    // test can block the runtime while this one awaits.
    async fn test_handle_gemini_no_key() {
        use crate::bus::Bus;
        // M23: shared env lock (see test_call_gemini_sync_no_key).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        unsafe { std::env::remove_var("GEMINI_API_KEY") };
        let bus = Arc::new(Bus::new());
        let _rx = bus.subscribe("web_interface");
        let msg = Message {
            to: "gemini".to_string(),
            from: "test".to_string(),
            data: r#"{"type":"chat_request","prompt":"hello","correlation_id":1}"#.to_string(),
            timestamp: 0,
        };
        // Should not panic — just publish an error to web_interface.
        handle_gemini_bus_message(msg, &bus, "gemini-2.0-flash").await;
    }

    // ── Task 221: tool-calling loop ──────────────────────────────────────────

    #[test]
    fn gemini_declarations_include_spawn_subagent() {
        // The commander cannot delegate on Gemini unless spawn_subagent is
        // declared. Shape must be Gemini's functionDeclarations form, not
        // the Ollama/OpenAI wrapper.
        let decls = gemini_function_declarations();
        let arr = decls.as_array().expect("array");
        assert!(!arr.is_empty(), "no tools declared at all");
        let spawn = arr
            .iter()
            .find(|d| d["name"] == "spawn_subagent")
            .expect("spawn_subagent must be declared for Gemini");
        assert!(
            !spawn["description"].as_str().unwrap_or("").is_empty(),
            "spawn_subagent needs a description"
        );
        assert!(
            spawn["parameters"].is_object(),
            "spawn_subagent needs a parameters schema"
        );
        assert!(
            spawn.get("function").is_none(),
            "must be Gemini shape, not the Ollama wrapper"
        );
    }

    #[test]
    fn gemini_declarations_sanitize_mcp_schemas() {
        // MCP servers (schemars) emit full JSON Schema: `$schema` at the top,
        // union `type` lists, and `anyOf` null-unions for `Option<T>`.
        // Gemini's functionDeclarations API 400s on all three (2026-10-10).
        let mut schema = serde_json::json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "query": { "type": ["string", "null"], "description": "search query" },
                "limit": { "anyOf": [{"type": "integer"}, {"type": "null"}] },
                "tags": { "type": "array", "items": { "type": ["string", "null"] } }
            },
            "required": ["query"]
        });
        sanitize_gemini_schema(&mut schema);
        assert!(schema.get("$schema").is_none(), "$schema must go");
        assert_eq!(schema["properties"]["query"]["type"], "string");
        assert_eq!(schema["properties"]["query"]["nullable"], true);
        assert_eq!(schema["properties"]["limit"]["type"], "integer");
        assert_eq!(schema["properties"]["limit"]["nullable"], true);
        assert!(schema["properties"]["limit"].get("anyOf").is_none());
        assert_eq!(schema["properties"]["tags"]["items"]["type"], "string");
        assert_eq!(schema["properties"]["tags"]["items"]["nullable"], true);
        // Non-union schemas pass through untouched.
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"][0], "query");
    }

    #[test]
    fn gemini_declarations_strip_additional_properties() {
        // MCP servers (schemars) emit `"additionalProperties": false` on
        // every object schema; Gemini's functionDeclarations API 400s on
        // it (Unknown name "additionalProperties" at
        // tools[0].function_declarations[N].parameters). The sanitizer
        // must strip it at every level while leaving the rest intact.
        let mut schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": { "type": "string" },
                "filter": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "tag": { "type": "string", "additionalProperties": false }
                    }
                },
                "items": {
                    "type": "array",
                    "items": { "type": "object", "additionalProperties": false }
                }
            },
            "required": ["query"]
        });
        sanitize_gemini_schema(&mut schema);
        assert!(
            schema.get("additionalProperties").is_none(),
            "top-level additionalProperties must go"
        );
        assert!(
            schema["properties"]["filter"]
                .get("additionalProperties")
                .is_none(),
            "nested additionalProperties must go"
        );
        assert!(
            schema["properties"]["filter"]["properties"]["tag"]
                .get("additionalProperties")
                .is_none(),
            "deeply nested additionalProperties must go"
        );
        assert!(
            schema["properties"]["items"]["items"]
                .get("additionalProperties")
                .is_none(),
            "additionalProperties inside array items must go"
        );
        // Everything else survives.
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["query"]["type"], "string");
        assert_eq!(
            schema["properties"]["filter"]["properties"]["tag"]["type"],
            "string"
        );
        assert_eq!(schema["required"][0], "query");
    }

    #[test]
    fn gemini_response_parsing_helpers() {
        let parts = serde_json::json!([
            {"text": "Working on it."},
            {"functionCall": {"name": "spawn_subagent", "args": {"task": "x", "backend": "auto"}}},
            {"functionCall": {"name": "get_beliefs", "args": {}}},
        ]);
        let calls = gemini_function_calls(&parts);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "spawn_subagent");
        assert_eq!(calls[0].1["task"], "x");
        assert_eq!(calls[1].0, "get_beliefs");
        assert_eq!(gemini_text_parts(&parts), "Working on it.");
        // Missing args default to {}.
        let no_args = serde_json::json!([{"functionCall": {"name": "list_tools"}}]);
        assert_eq!(gemini_function_calls(&no_args)[0].1, json!({}));
    }

    // NOTE: multi_thread flavor — tool_definitions() bridges into the MCP
    // runtime via block_in_place, which panics on a current-thread runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_tool_loop_emits_spawn_subagent_call() {
        // Task 221.4: headless drill — the Gemini path must emit a
        // spawn_subagent tool call and publish the tool_call bus message the
        // UI delegation cards render. No real API key, no real sub-agent.
        crate::io::ollama::ensure_crypto_provider();
        let _tl = crate::tools::subagent_tool::test_env_lock();
        // SAFETY: test-scoped env manipulation under the shared test lock.
        unsafe {
            std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1");
            std::env::set_var(
                "HELIX_SPEND_FILE",
                std::env::temp_dir().join("helix-test-spend-221.json"),
            );
        }

        let mut server = mockito::Server::new_async().await;
        let path = "/v1beta/models/test-model:generateContent";
        // One mock, sequenced responses via a hit counter: turn 1 returns a
        // functionCall, turn 2 returns final text. (mockito matches FIFO, so
        // two same-path mocks can't be ordered reliably.)
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_cb = hits.clone();
        let mock = server
            .mock("POST", path)
            // Task 330 (C1): the key must arrive as a header, never in
            // the URL — the mock proves both (header present, no query).
            .match_header("x-goog-api-key", "fake-test-key")
            .match_query(mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_chunked_body(move |w: &mut dyn std::io::Write| {
                let n = hits_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = if n == 0 {
                    r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"spawn_subagent","args":{"task":"plan a rust bot app","backend":"auto"}}}]}}]}"#
                } else {
                    r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Delegated. The sub-agent is planning the Rust bot."}]}}]}"#
                };
                w.write_all(body.as_bytes())
            })
            .expect(2)
            .create_async()
            .await;

        let bus = Arc::new(Bus::new());
        let mut rx = bus.subscribe("web_interface");
        let client = shared_client();
        let url = format!("{}{}", server.url(), path);

        let (out, _stats) = call_gemini_tools(
            &client,
            &url,
            "fake-test-key",
            "run a sub agent to plan a rust bot",
            &bus,
        )
        .await
        .expect("tool loop should complete");
        assert!(
            out.contains("Delegated"),
            "expected the model's final text, got: {}",
            out
        );

        mock.assert_async().await;

        // The tool_call bus message is the UI contract (delegation cards).
        let mut saw_spawn = false;
        while let Ok(msg) = rx.try_recv() {
            if let Ok(v) = serde_json::from_str::<Value>(&msg.data)
                && v["type"] == "tool_call"
                && v["tool"] == "spawn_subagent"
            {
                saw_spawn = true;
                assert!(
                    v["args"]["task"]
                        .as_str()
                        .unwrap_or("")
                        .contains("rust bot"),
                    "args not forwarded: {}",
                    v["args"]
                );
                assert!(
                    v["result_preview"]
                        .as_str()
                        .unwrap_or("")
                        .contains("subagent-test-stub")
                );
            }
        }
        assert!(saw_spawn, "expected a spawn_subagent tool_call on the bus");

        unsafe {
            std::env::remove_var("HELIX_SUBAGENT_TEST_STUB");
            std::env::remove_var("HELIX_SPEND_FILE");
        }
    }

    // NOTE: multi_thread flavor — tool_definitions() bridges into the MCP
    // runtime via block_in_place, which panics on a current-thread runtime.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gemini_tool_loop_transient_503_does_not_replay_tool_calls() {
        // H4 (task 373): a transient failure in round 2 must retry only
        // round 2's HTTP call — round 1's tool must NOT be re-executed.
        // Before the fix the outer retry replayed the whole loop, so the
        // tool ran twice (duplicate side effects, double billing).
        crate::io::ollama::ensure_crypto_provider();
        let _tl = crate::tools::subagent_tool::test_env_lock();
        // SAFETY: test-scoped env manipulation under the shared test lock.
        unsafe {
            std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1");
            std::env::set_var(
                "HELIX_SPEND_FILE",
                std::env::temp_dir().join("helix-test-spend-373.json"),
            );
        }

        let mut server = mockito::Server::new_async().await;
        let path = "/v1beta/models/test-model:generateContent";
        // Round 1: a functionCall. Round 2, first try: 503 (transient).
        // Round 2, retry: final text. Mockito matches same-path mocks in
        // creation order (FIFO), so the three mocks fire in sequence.
        let mock1 = server
            .mock("POST", path)
            .match_header("x-goog-api-key", "fake-test-key")
            .match_query(mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"spawn_subagent","args":{"task":"plan a rust bot app","backend":"auto"}}}]}}]}"#)
            .expect(1)
            .create_async()
            .await;
        let mock2 = server
            .mock("POST", path)
            .match_header("x-goog-api-key", "fake-test-key")
            .match_query(mockito::Matcher::Missing)
            .with_status(503)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":{"message":"overloaded"}}"#)
            .expect(1)
            .create_async()
            .await;
        let mock3 = server
            .mock("POST", path)
            .match_header("x-goog-api-key", "fake-test-key")
            .match_query(mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Delegated. The sub-agent is planning the Rust bot."}]}}]}"#)
            .expect(1)
            .create_async()
            .await;

        let bus = Arc::new(Bus::new());
        let mut rx = bus.subscribe("web_interface");
        let client = shared_client();
        let url = format!("{}{}", server.url(), path);

        let (out, _stats) = call_gemini_tools(
            &client,
            &url,
            "fake-test-key",
            "run a sub agent to plan a rust bot",
            &bus,
        )
        .await
        .expect("tool loop should complete after the transient 503");
        assert!(
            out.contains("Delegated"),
            "expected the model's final text, got: {}",
            out
        );

        mock1.assert_async().await;
        mock2.assert_async().await;
        mock3.assert_async().await;

        // The tool must have run exactly once — a replay would publish
        // its tool_call bus message twice.
        let mut spawn_calls = 0;
        while let Ok(msg) = rx.try_recv() {
            if let Ok(v) = serde_json::from_str::<Value>(&msg.data)
                && v["type"] == "tool_call"
                && v["tool"] == "spawn_subagent"
            {
                spawn_calls += 1;
            }
        }
        assert_eq!(
            spawn_calls, 1,
            "round-1 tool must not be replayed after a round-2 failure"
        );

        unsafe {
            std::env::remove_var("HELIX_SUBAGENT_TEST_STUB");
            std::env::remove_var("HELIX_SPEND_FILE");
        }
    }
    #[test]
    fn gemini_text_skips_thought_first_part() {
        let v = json!({"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"thinking","thought":true},{"text":"hel"},{"text":"lo"}]}}]});
        assert_eq!(gemini_response_text(&v).unwrap(), "hello");
    }
    #[test]
    fn gemini_empty_names_finish_reason() {
        let v = json!({"candidates":[{"finishReason":"MAX_TOKENS","content":{"parts":[]}}]});
        assert!(
            gemini_response_text(&v)
                .unwrap_err()
                .to_string()
                .contains("MAX_TOKENS")
        );
    }
}
