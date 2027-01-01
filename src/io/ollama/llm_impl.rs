use async_trait::async_trait;
use log::warn;
use reqwest::Client;
use serde_json::{Value, json};

use super::llm_trait::OllamaLlm;
use crate::cpu::interfaces::LlmInterface;
use crate::io::ollama::{
    BackendKind, apply_auth, build_client, messages_for_openai, normalize_openai_response,
    repair_tool_call_history, tool_arguments_value,
};
use crate::io::retry::{RetryError, RetryPolicy, is_retryable_reqwest_error, is_retryable_status};
use crate::node_result::NodeResult;

/// Default cap on tool-call rounds in one `chat_with_tools` run (task 425.3).
///
/// 10 rounds was too small for any multi-message extraction job: a finance
/// batch needs 1 Gmail search + up to 10 message reads + 1 deterministic
/// parse call + the final answer (~13 rounds), so the cap is 25 — headroom
/// for a re-read or two, still a hard bound against an infinite loop. A
/// per-task budget overrides this via `with_max_tool_rounds` (clamped to
/// `MAX_TOOL_ROUNDS_LIMIT`).
/// Task 498 (audit H2): bound one tool result fed back into the
/// sub-agent history, mirroring the commander path's 8k head cap.
fn bound_tool_result(result: &str) -> &str {
    crate::utils::truncate_str(result, super::tools::MAX_TOOL_RESULT_CHARS)
}

pub const DEFAULT_MAX_TOOL_ROUNDS: usize = 25;
/// Hard ceiling for a per-task round budget.
pub const MAX_TOOL_ROUNDS_LIMIT: usize = 100;

/// Per-request generation bounds (task 505.6). Unbounded requests let
/// Magnitude default to high reasoning with a 32768-token cap; at
/// ~34 tok/s one round can outlive the whole eval task timeout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerationBounds {
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
}

/// One finished model round: (round number 1-based, wall ms, tool
/// names called; empty on the final-answer round).
pub type RoundProgress = std::sync::Arc<dyn Fn(usize, u64, &[String]) + Send + Sync>;

/// One recorded tool call (task 506, eval trajectory steps).
#[derive(Debug, Clone, Default)]
pub struct RecordedCall {
    pub id: String,
    pub name: String,
    /// Bounded arguments (serialized cap applied by recorder).
    pub arguments: Value,
}

/// One recorded tool result (task 506).
#[derive(Debug, Clone, Default)]
pub struct RecordedResult {
    pub id: String,
    /// Bounded head of the result as fed back to the model.
    pub content: String,
    pub bytes: usize,
}

/// One recorded model round (task 506): real steps for eval ATIF,
/// replacing the synthetic two-step trajectory. Opt-in only;
/// commander/sub-agent paths unchanged when no recorder is set.
#[derive(Debug, Clone, Default)]
pub struct RecordedRound {
    pub round: usize,
    pub wall_ms: u64,
    pub content: String,
    pub calls: Vec<RecordedCall>,
    pub results: Vec<RecordedResult>,
}

pub type RoundRecorder = std::sync::Arc<std::sync::Mutex<Vec<RecordedRound>>>;

fn bounded_args(args: &Value) -> Value {
    let s = serde_json::to_string(args).unwrap_or_default();
    if s.len() <= 1000 {
        args.clone()
    } else {
        json!({"truncated": crate::utils::truncate_str(&s, 1000)})
    }
}

fn record_result(recorder: &Option<RoundRecorder>, result: RecordedResult) {
    if let Some(recorder) = recorder
        && let Ok(mut rounds) = recorder.lock()
        && let Some(last) = rounds.last_mut()
    {
        last.results.push(result);
    }
}

/// Apply bounds to a request body per wire kind. OpenAI-kind gets
/// `max_tokens` + `reasoning_effort`; Ollama maps the cap to
/// `options.num_predict` and ignores reasoning effort (no such knob).
pub fn apply_generation_bounds(body: &mut Value, kind: BackendKind, bounds: &GenerationBounds) {
    match kind {
        BackendKind::OpenAi => {
            if let Some(max) = bounds.max_tokens {
                body["max_tokens"] = json!(max);
            }
            if let Some(effort) = &bounds.reasoning_effort {
                body["reasoning_effort"] = json!(effort);
            }
        }
        BackendKind::Ollama => {
            if let Some(max) = bounds.max_tokens {
                body["options"] = json!({"num_predict": max});
            }
        }
    }
}

/// Concrete implementation of `OllamaLlm` for the Ollama backend.
pub struct OllamaLlmImpl {
    pub base_url: String,
    pub model: String,
    /// Wire protocol (task 437): Ollama native or OpenAI-compat.
    pub kind: BackendKind,
    api_key: Option<String>,
    client: Client,
    max_tool_rounds: usize,
    retry_policy: RetryPolicy,
    bounds: GenerationBounds,
    round_progress: Option<RoundProgress>,
    round_recorder: Option<RoundRecorder>,
}

impl OllamaLlmImpl {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self::with_kind(base_url, model, BackendKind::Ollama, None)
    }

    /// Construct for a specific protocol kind (+ optional bearer api_key
    /// for llama-server `--api-key`). The key is never logged.
    pub fn with_kind(
        base_url: impl Into<String>,
        model: impl Into<String>,
        kind: BackendKind,
        api_key: Option<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            kind,
            api_key,
            client: build_client(),
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            retry_policy: RetryPolicy::default(),
            bounds: GenerationBounds::default(),
            round_progress: None,
            round_recorder: None,
        }
    }

    /// Override the tool-round cap for this instance (task 425.3: per-task
    /// budget). Clamped to 1..=`MAX_TOOL_ROUNDS_LIMIT`.
    pub fn with_max_tool_rounds(mut self, max: usize) -> Self {
        self.max_tool_rounds = max.clamp(1, MAX_TOOL_ROUNDS_LIMIT);
        self
    }

    /// Override the HTTP retry policy (task 425.4). Tests use a fast policy
    /// so retry tests do not sleep the production 2s+ backoff.
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Bound per-request generation (task 505.6, eval profiles).
    pub fn with_generation_bounds(mut self, bounds: GenerationBounds) -> Self {
        self.bounds = bounds;
        self
    }

    /// Report each finished model round (task 505.6 eval progress).
    pub fn with_round_progress(mut self, progress: RoundProgress) -> Self {
        self.round_progress = Some(progress);
        self
    }

    /// Record real per-round steps (task 506, eval only).
    pub fn with_round_recorder(mut self, recorder: RoundRecorder) -> Self {
        self.round_recorder = Some(recorder);
        self
    }
}

#[async_trait]
impl OllamaLlm for OllamaLlmImpl {
    async fn generate(&self, prompt: &str) -> anyhow::Result<String> {
        // OpenAI-compat has no /api/generate: map to a single-user-message
        // chat completion (task 437).
        let (url, mut body) = match self.kind {
            BackendKind::Ollama => (
                format!("{}/api/generate", self.base_url),
                json!({
                    "model": self.model,
                    "prompt": prompt,
                    "stream": false,
                    "keep_alive": super::OLLAMA_KEEP_ALIVE
                }),
            ),
            BackendKind::OpenAi => (
                format!("{}/v1/chat/completions", self.base_url),
                json!({
                    "model": self.model,
                    "messages": [{"role": "user", "content": prompt}],
                    "stream": false
                }),
            ),
        };
        apply_generation_bounds(&mut body, self.kind, &self.bounds);
        let resp = apply_auth(self.client.post(url).json(&body), self.api_key.as_deref())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!(
                "{} generate failed (HTTP {}): {}",
                self.kind.label(),
                status,
                body
            );
        }
        let parsed: Value = resp.json().await?;
        let content = match self.kind {
            BackendKind::Ollama => parsed["response"].as_str().unwrap_or("").to_string(),
            BackendKind::OpenAi => parsed["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string(),
        };
        Ok(content)
    }

    async fn chat(&self, messages: &[Value]) -> anyhow::Result<String> {
        let (url, mut body) = match self.kind {
            BackendKind::Ollama => (
                format!("{}/api/chat", self.base_url),
                json!({
                    "model": self.model,
                    "messages": repair_tool_call_history(messages),
                    "stream": false,
                    "keep_alive": super::OLLAMA_KEEP_ALIVE
                }),
            ),
            BackendKind::OpenAi => (
                format!("{}/v1/chat/completions", self.base_url),
                json!({
                    "model": self.model,
                    "messages": messages_for_openai(messages),
                    "stream": false
                }),
            ),
        };
        apply_generation_bounds(&mut body, self.kind, &self.bounds);
        let resp = apply_auth(self.client.post(url).json(&body), self.api_key.as_deref())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!(
                "{} chat failed (HTTP {}): {}",
                self.kind.label(),
                status,
                body
            );
        }
        let parsed: Value = resp.json().await?;
        let content = match self.kind {
            BackendKind::Ollama => parsed["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            BackendKind::OpenAi => parsed["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string(),
        };
        Ok(content)
    }

    async fn chat_with_tools(
        &self,
        messages: &[Value],
        tools_json: Value,
    ) -> anyhow::Result<String> {
        let mut history = messages.to_vec();
        // Task 503: refs created in this run are scoped to it alone.
        let ref_ctx = crate::tool_refs::ToolContext::subagent_run();
        let max_tool_rounds = self.max_tool_rounds;
        let mut tool_rounds = 0usize;
        let mut force_final = false;
        let mut last_sig = String::new();
        let mut repeat_count = 0usize;

        loop {
            // Task 498 (audit H2): mirror the commander bounds. This
            // sub-agent loop previously had no compressor, no history
            // cap, and no tool-result truncation, so one huge tool
            // result resent every round (O(n^2) tokens, context
            // overflow risk).
            crate::context_compressor::compress_messages(
                &mut history,
                crate::context_compressor::settings_for_model(&self.model),
            );
            super::tools::cap_history(&mut history);

            // H4 (task 373), mirrored from the commander path in `mod.rs` by
            // task 425.4: retry THIS round's HTTP call inside the loop, not
            // the loop as a whole, so a failed round never replays earlier
            // tool rounds (duplicating side effects and re-billing). 429 /
            // 503 / 5xx retry (honouring Retry-After); other 4xx fail fast.
            // The body is only read for a fatal status, so a retryable
            // response is dropped unparsed. The driver re-sends the HTTP
            // request only; it never re-runs the caller's work.
            let mut request_body = match self.kind {
                BackendKind::Ollama => json!({
                    "model": self.model,
                    "messages": repair_tool_call_history(&history),
                    "tools": if force_final { json!([]) } else { tools_json.clone() },
                    "stream": false,
                    "keep_alive": super::OLLAMA_KEEP_ALIVE
                }),
                BackendKind::OpenAi => json!({
                    "model": self.model,
                    "messages": messages_for_openai(&history),
                    "tools": if force_final { json!([]) } else { tools_json.clone() },
                    "stream": false
                }),
            };
            apply_generation_bounds(&mut request_body, self.kind, &self.bounds);
            let round_started = std::time::Instant::now();
            let policy = self.retry_policy;
            let client = self.client.clone();
            let base_url = self.base_url.clone();
            let kind = self.kind;
            let api_key = self.api_key.clone();
            let resp = crate::io::retry::retry_with_backoff(&policy, |attempt| {
                let client = client.clone();
                let url = match kind {
                    BackendKind::Ollama => format!("{}/api/chat", base_url),
                    BackendKind::OpenAi => format!("{}/v1/chat/completions", base_url),
                };
                let body = request_body.clone();
                let api_key = api_key.clone();
                async move {
                    let req = apply_auth(client.post(url).json(&body), api_key.as_deref());
                    match req.send().await {
                        Err(e) => {
                            let mapped: Box<dyn std::error::Error + Send + Sync> = if e.is_timeout()
                            {
                                format!("request timed out: {}", e).into()
                            } else if e.is_connect() {
                                format!("connection error: {}", e).into()
                            } else {
                                format!("HTTP error: {}", e).into()
                            };
                            if is_retryable_reqwest_error(&e) {
                                Err(RetryError::Retryable {
                                    source: mapped,
                                    delay: policy.backoff_delay(attempt),
                                })
                            } else {
                                Err(RetryError::Fatal(mapped))
                            }
                        }
                        Ok(resp) => {
                            let status = resp.status();
                            if status.is_success() {
                                Ok(resp)
                            } else if is_retryable_status(status) {
                                let delay = policy.delay_for_response(attempt, resp.headers());
                                Err(RetryError::Retryable {
                                    source: format!("{} returned HTTP {}", kind.label(), status)
                                        .into(),
                                    delay,
                                })
                            } else {
                                // Fatal: read the body so the error is diagnosable.
                                let body = resp.text().await.unwrap_or_default();
                                Err(RetryError::Fatal(
                                    format!("{} returned HTTP {}: {}", kind.label(), status, body)
                                        .into(),
                                ))
                            }
                        }
                    }
                }
            })
            .await
            .map_err(|e| {
                // Task 425.8: the failure names the backend and the attempt
                // budget, so a live failure is distinguishable from a
                // loop-limit or empty-content failure.
                anyhow::anyhow!(
                    "{} chat_with_tools failed after {} attempts (backend={} model={}): {}",
                    self.kind.label(),
                    policy.max_attempts,
                    self.base_url,
                    self.model,
                    e
                )
            })?;

            let raw: Value = resp.json().await?;
            // Normalise OpenAI choices[0].message into the internal
            // {message} shape (string tool arguments preserved for echo).
            let parsed: Value = match self.kind {
                BackendKind::Ollama => raw,
                BackendKind::OpenAi => normalize_openai_response(&raw),
            };
            let msg = &parsed["message"];
            if let Some(progress) = &self.round_progress {
                let names: Vec<String> = msg["tool_calls"]
                    .as_array()
                    .map(|calls| {
                        calls
                            .iter()
                            .filter_map(|c| c["function"]["name"].as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                progress(
                    tool_rounds + 1,
                    round_started.elapsed().as_millis() as u64,
                    &names,
                );
            }
            if let Some(recorder) = &self.round_recorder {
                let calls = msg["tool_calls"]
                    .as_array()
                    .map(|calls| {
                        calls
                            .iter()
                            .map(|c| RecordedCall {
                                id: c["id"].as_str().unwrap_or("").to_string(),
                                name: c["function"]["name"].as_str().unwrap_or("").to_string(),
                                arguments: bounded_args(&tool_arguments_value(
                                    &c["function"]["arguments"],
                                )),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if let Ok(mut rounds) = recorder.lock() {
                    let round_no = rounds.len() + 1;
                    rounds.push(RecordedRound {
                        round: round_no,
                        wall_ms: round_started.elapsed().as_millis() as u64,
                        content: msg["content"].as_str().unwrap_or("").to_string(),
                        calls,
                        results: Vec::new(),
                    });
                }
            }
            history.push(msg.clone());

            if let Some(tool_calls) = msg["tool_calls"].as_array().filter(|a| !a.is_empty()) {
                tool_rounds += 1;
                // Repeat detection: same name+args 3x = stuck loop.
                let sig = serde_json::to_string(tool_calls).unwrap_or_default();
                if sig == last_sig {
                    repeat_count += 1;
                } else {
                    repeat_count = 1;
                    last_sig = sig;
                }
                if force_final {
                    anyhow::bail!(
                        "{} tool-call loop exceeded safety limit (backend={} model={} rounds_used={} max={})",
                        self.kind.label(),
                        self.base_url,
                        self.model,
                        tool_rounds,
                        max_tool_rounds
                    );
                }
                if tool_rounds > max_tool_rounds || repeat_count >= 3 {
                    // Grace round: no tools, demand final answer from
                    // results already gathered instead of hard error.
                    force_final = true;
                    // Task 505.7: answer the unexecuted calls first — a user
                    // message directly after tool_calls orphans them and
                    // strict OpenAI-compat backends reject with HTTP 400.
                    for tool in tool_calls {
                        let note =
                            "Tool call was not executed: tool budget exhausted or repeated calls.";
                        record_result(
                            &self.round_recorder,
                            RecordedResult {
                                id: tool["id"].as_str().unwrap_or("").to_string(),
                                content: note.to_string(),
                                bytes: note.len(),
                            },
                        );
                        history
                            .push(json!({"role":"tool","tool_call_id":tool["id"],"content":note}));
                    }
                    history.push(json!({"role":"user","content":"Stop calling tools. You have used your tool budget or are repeating calls. Give your final answer now from the tool results above; state plainly anything you could not finish."}));
                    continue;
                }

                for tool in tool_calls {
                    let name = tool["function"]["name"].as_str().unwrap_or("");
                    // OpenAI wire: arguments is a JSON string; Ollama: object.
                    let args = tool_arguments_value(&tool["function"]["arguments"]);
                    // Task 498 (audit H2): tools::execute is blocking
                    // (shell, MCP, sub-agent spawn); running it inline
                    // pinned a Tokio worker for the tool's lifetime.
                    // block_in_place lets the runtime grow a replacement
                    // worker, as on the commander path. It panics on a
                    // current-thread runtime (unit tests), so fall back
                    // to a direct call there.
                    let name_owned = name.to_string();
                    let args_owned = args.clone();
                    let ctx_owned = ref_ctx.clone();
                    let run = move || {
                        crate::tool_refs::with_context(ctx_owned, || {
                            crate::tools::execute(&name_owned, &args_owned)
                        })
                    };
                    let tool_result = match tokio::runtime::Handle::try_current() {
                        Ok(handle)
                            if handle.runtime_flavor()
                                == tokio::runtime::RuntimeFlavor::MultiThread =>
                        {
                            tokio::task::block_in_place(run)
                        }
                        _ => run(),
                    };

                    record_result(
                        &self.round_recorder,
                        RecordedResult {
                            id: tool["id"].as_str().unwrap_or("").to_string(),
                            content: crate::utils::truncate_str(&tool_result, 2000).to_string(),
                            bytes: tool_result.len(),
                        },
                    );
                    history.push(json!({
                        "role": "tool",
                        "tool_call_id": tool["id"],
                        // Task 498: same 8k head cap as the commander
                        // path; unbounded results resent every round.
                        "content": bound_tool_result(&tool_result)
                    }));
                }
            } else {
                let content = msg["content"].as_str().unwrap_or("").to_string();
                if content.is_empty() {
                    // Task 334, mirrored from the commander path by task
                    // 425.4: log the raw message the model actually
                    // returned (truncated) and carry it in the error, so a
                    // live failure is diagnosable — we could not tell a
                    // truly-empty reply from a `thinking`-only reply or a
                    // malformed tool call. (No secrets here: `msg` is model
                    // output, and the truncate keeps the log line bounded.)
                    let raw = serde_json::to_string(msg).unwrap_or_default();
                    let raw_trunc = crate::utils::truncate_str(&raw, 500).to_string();
                    warn!(
                        "{} empty content: model={} backend={} rounds_used={} raw_msg={}",
                        self.kind.label(),
                        self.model,
                        self.base_url,
                        tool_rounds,
                        raw_trunc
                    );
                    anyhow::bail!(
                        "{} returned empty content (backend={} model={} rounds_used={} raw_msg={})",
                        self.kind.label(),
                        self.base_url,
                        self.model,
                        tool_rounds,
                        raw_trunc
                    );
                }
                return Ok(content);
            }
        }
    }

    fn model_name(&self) -> &str {
        &self.model
    }
}

// Implement LlmInterface so OllamaLlmImpl can be used with Cpu<L>
#[async_trait]
impl LlmInterface for OllamaLlmImpl {
    async fn call(&self, _model: &str, prompt: &str, _params: &Value) -> NodeResult {
        match self.generate(prompt).await {
            Ok(text) => NodeResult::Text(text),
            Err(e) => NodeResult::Error(e.to_string()),
        }
    }

    async fn summarize(&self, text: &str) -> NodeResult {
        let prompt = format!("Summarize the following text concisely:\n\n{}", text);
        match self.generate(&prompt).await {
            Ok(summary) => NodeResult::Text(summary),
            Err(e) => NodeResult::Error(e.to_string()),
        }
    }
}

// --------------------------- Tests ---------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_ollama_llm_impl_model_name() {
        crate::io::ollama::ensure_crypto_provider();
        let llm = OllamaLlmImpl::new("http://localhost:11434", "llama3.2");
        assert_eq!(llm.model_name(), "llama3.2");
    }

    #[tokio::test]
    #[ignore = "needs a live Ollama at localhost:11434"]
    async fn test_generate_live() {
        let llm = OllamaLlmImpl::new("http://localhost:11434", "llama3.2");
        let result = llm.generate("Say hello in one word.").await;
        assert!(result.is_ok());
        let text = result.unwrap();
        assert!(!text.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Ollama at localhost:11434"]
    async fn test_chat_live() {
        let llm = OllamaLlmImpl::new("http://localhost:11434", "llama3.2");
        let messages = vec![json!({"role": "user", "content": "What is 2+2?"})];
        let result = llm.chat(&messages).await;
        assert!(result.is_ok());
    }

    // ── Task 425: tool-round cap, HTTP retry, empty-content diagnostics ──

    /// Fast retry policy for tests: the production policy sleeps 2s+ between
    /// attempts; tests must not pay that.
    fn fast_retry_policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 5,
            base_delay_ms: 1,
            max_delay_ms: 10,
        }
    }

    fn chat_response(content: &str) -> String {
        json!({"model": "test", "message": {"role": "assistant", "content": content}}).to_string()
    }

    fn tool_call_response(tool_name: &str) -> String {
        json!({"model": "test", "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "call-1", "function": {"name": tool_name, "arguments": {}}}]
        }})
        .to_string()
    }

    #[tokio::test]
    async fn chat_with_tools_retries_503_then_succeeds() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        // FIFO: two 503s, then the 200.
        let m503 = server
            .mock("POST", "/api/chat")
            .with_status(503)
            .with_body("unavailable")
            .expect(2)
            .create_async()
            .await;
        let m200 = server
            .mock("POST", "/api/chat")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(chat_response("done"))
            .expect(1)
            .create_async()
            .await;
        let llm =
            OllamaLlmImpl::new(server.url(), "test-model").with_retry_policy(fast_retry_policy());
        let out = llm
            .chat_with_tools(&[json!({"role": "user", "content": "hi"})], json!([]))
            .await;
        assert_eq!(out.unwrap(), "done");
        m503.assert_async().await;
        m200.assert_async().await;
    }

    #[tokio::test]
    async fn chat_with_tools_503_exhaustion_reports_attempts_and_backend() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        let m503 = server
            .mock("POST", "/api/chat")
            .with_status(503)
            .with_body("unavailable")
            .expect(5)
            .create_async()
            .await;
        let llm =
            OllamaLlmImpl::new(server.url(), "test-model").with_retry_policy(fast_retry_policy());
        let err = llm
            .chat_with_tools(&[json!({"role": "user", "content": "hi"})], json!([]))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed after 5 attempts"), "got: {err}");
        assert!(err.contains(&server.url()), "got: {err}");
        assert!(err.contains("test-model"), "got: {err}");
        m503.assert_async().await;
    }

    #[tokio::test]
    async fn chat_with_tools_cap_grace_round_returns_final() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        // Every round returns a tool call for an unknown (side-effect-free)
        // tool; the loop must bail after max+1 rounds, not spin forever.
        let m = server
            .mock("POST", "/api/chat")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(tool_call_response("totally_unknown_tool_xyz"))
            .expect(3)
            .create_async()
            .await;
        let mfinal = server
            .mock("POST", "/api/chat")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(chat_response("partial answer"))
            .expect(1)
            .create_async()
            .await;
        let llm = OllamaLlmImpl::new(server.url(), "test-model")
            .with_max_tool_rounds(2)
            .with_retry_policy(fast_retry_policy());
        let out = llm
            .chat_with_tools(&[json!({"role": "user", "content": "hi"})], json!([]))
            .await
            .unwrap();
        assert_eq!(out, "partial answer");
        m.assert_async().await;
        mfinal.assert_async().await;
    }

    #[tokio::test]
    async fn chat_with_tools_empty_content_carries_raw_msg() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/api/chat")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"model": "test", "message": {"role": "assistant", "content": "", "thinking": "hmm"}})
                    .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let llm =
            OllamaLlmImpl::new(server.url(), "test-model").with_retry_policy(fast_retry_policy());
        let err = llm
            .chat_with_tools(&[json!({"role": "user", "content": "hi"})], json!([]))
            .await
            .unwrap_err()
            .to_string();
        // Distinguishable from the loop-limit error, and it carries the
        // backend, the loop state, and the raw message that was discarded.
        assert!(err.contains("empty content"), "got: {err}");
        assert!(!err.contains("safety limit"), "got: {err}");
        assert!(err.contains("rounds_used=0"), "got: {err}");
        assert!(err.contains("raw_msg="), "got: {err}");
        assert!(err.contains("hmm"), "got: {err}");
        m.assert_async().await;
    }

    // ── Task 437: OpenAI-compat client path (mock /v1, the same shape
    // Ollama's own /v1 endpoint serves — de-risk before llama-server) ──

    fn openai_llm(url: String) -> OllamaLlmImpl {
        OllamaLlmImpl::with_kind(
            url,
            "gemma-4-26b",
            BackendKind::OpenAi,
            Some("test-key".into()),
        )
        .with_retry_policy(fast_retry_policy())
    }

    #[tokio::test]
    async fn openai_chat_reads_choices_message_and_sends_bearer() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/v1/chat/completions")
            .match_header("authorization", "Bearer test-key")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"choices":[{"message":{"role":"assistant","content":"hello"}}],
                       "usage":{"prompt_tokens":3,"completion_tokens":1}})
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let out = openai_llm(server.url())
            .chat(&[json!({"role": "user", "content": "hi"})])
            .await
            .unwrap();
        assert_eq!(out, "hello");
        m.assert_async().await;
    }

    #[tokio::test]
    async fn openai_generate_maps_to_single_user_chat_completion() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/v1/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"choices":[{"message":{"role":"assistant","content":"generated"}}]})
                    .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let out = openai_llm(server.url()).generate("say hi").await.unwrap();
        assert_eq!(out, "generated");
        m.assert_async().await;
    }

    #[tokio::test]
    async fn openai_tool_calls_string_arguments_round_trip() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        // Round 1: tool call with STRING arguments (OpenAI wire shape).
        let m1 = server
            .mock("POST", "/v1/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"choices":[{"message":{"role":"assistant","content":null,
                    "tool_calls":[{"id":"call_1","type":"function",
                    "function":{"name":"totally_unknown_tool_xyz","arguments":"{}"}}]}}]})
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        // Round 2: history echo must carry arguments as a string again.
        let m2 = server
            .mock("POST", "/v1/chat/completions")
            .match_body(mockito::Matcher::Regex(r#""arguments":"\{\}""#.to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"choices":[{"message":{"role":"assistant","content":"final answer"}}]})
                    .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let out = openai_llm(server.url())
            .chat_with_tools(&[json!({"role": "user", "content": "hi"})], json!([]))
            .await
            .unwrap();
        assert_eq!(out, "final answer");
        m1.assert_async().await;
        m2.assert_async().await;
    }

    #[test]
    fn tool_result_bounded_to_commander_cap() {
        // Task 498 (audit H2): a 200 KB tool result must not resend
        // whole every sub-agent round.
        let huge = "x".repeat(200_000);
        assert_eq!(
            bound_tool_result(&huge).len(),
            super::super::tools::MAX_TOOL_RESULT_CHARS
        );
        assert_eq!(bound_tool_result("short"), "short");
    }

    #[test]
    fn generation_bounds_shape_per_kind() {
        let bounds = GenerationBounds {
            max_tokens: Some(4096),
            reasoning_effort: Some("none".to_string()),
        };
        let mut openai = json!({"model": "m"});
        apply_generation_bounds(&mut openai, BackendKind::OpenAi, &bounds);
        assert_eq!(openai["max_tokens"], json!(4096));
        assert_eq!(openai["reasoning_effort"], json!("none"));
        let mut ollama = json!({"model": "m"});
        apply_generation_bounds(&mut ollama, BackendKind::Ollama, &bounds);
        assert_eq!(ollama["options"]["num_predict"], json!(4096));
        assert!(ollama.get("reasoning_effort").is_none());
        let mut plain = json!({"model": "m"});
        apply_generation_bounds(
            &mut plain,
            BackendKind::OpenAi,
            &GenerationBounds::default(),
        );
        assert!(plain.get("max_tokens").is_none());
    }

    #[tokio::test]
    async fn no_retry_policy_makes_single_attempt_and_reports_rounds() {
        crate::io::ollama::ensure_crypto_provider();
        let mut server = mockito::Server::new_async().await;
        let m503 = server
            .mock("POST", "/api/chat")
            .with_status(503)
            .with_body("unavailable")
            .expect(1)
            .create_async()
            .await;
        let llm = OllamaLlmImpl::new(server.url(), "test-model")
            .with_retry_policy(RetryPolicy::no_retry());
        let err = llm
            .chat_with_tools(&[json!({"role": "user", "content": "hi"})], json!([]))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed after 1 attempts"), "got: {err}");
        m503.assert_async().await;

        // Round progress: one tool round, then final.
        let mut server = mockito::Server::new_async().await;
        let _m1 = server
            .mock("POST", "/api/chat")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(tool_call_response("totally_unknown_tool_xyz"))
            .expect(1)
            .create_async()
            .await;
        let _m2 = server
            .mock("POST", "/api/chat")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(chat_response("done"))
            .expect(1)
            .create_async()
            .await;
        let rounds = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = rounds.clone();
        let llm = OllamaLlmImpl::new(server.url(), "test-model")
            .with_retry_policy(RetryPolicy::no_retry())
            .with_round_progress(std::sync::Arc::new(move |round, _wall, tools| {
                sink.lock().unwrap().push((round, tools.to_vec()));
            }));
        assert_eq!(
            llm.chat_with_tools(&[json!({"role": "user", "content": "hi"})], json!([]))
                .await
                .unwrap(),
            "done"
        );
        assert_eq!(
            *rounds.lock().unwrap(),
            vec![
                (1, vec!["totally_unknown_tool_xyz".to_string()]),
                (2, Vec::new())
            ]
        );
    }

    #[test]
    fn default_tool_round_cap_is_25() {
        // Task 425.3: the raised default must stay pinned — a future
        // refactor that silently drops it back to 10 re-breaks every
        // multi-message extraction job.
        assert_eq!(DEFAULT_MAX_TOOL_ROUNDS, 25);
        assert_eq!(MAX_TOOL_ROUNDS_LIMIT, 100);
    }
}
