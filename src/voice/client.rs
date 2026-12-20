//! Voice-box HTTP client (tasks 267.2, 268.2).
//!
//! Talks to the audio.cpp server's OpenAI-compatible endpoints:
//! - TTS: POST {base}/v1/audio/speech  {model, input, voice, response_format}
//!   -> WAV bytes.
//! - STT: POST {base}/v1/audio/transcriptions (multipart: file, model?, language?)
//!   -> {"text": "..."}.
//!
//! Secrets hygiene (task 265): failures log metadata only (status codes,
//! byte sizes, endpoint names). Audio bytes, spoken text and transcripts are
//! NEVER logged.

use log::warn;
use std::fmt;
use std::time::Duration;

use super::config::{AgentVoice, VoiceConfig};

/// Typed voice-box errors. Display strings are metadata-only by construction.
#[derive(Debug)]
pub enum VoiceError {
    /// Transport / protocol failure talking to the voice box.
    Http(String),
    /// The voice box did not answer within `timeout_ms`.
    Timeout,
    /// Non-2xx from the voice box.
    BadStatus(u16),
    /// TTS response was not a RIFF/WAVE payload.
    InvalidAudio(&'static str),
    /// STT returned no usable transcript.
    EmptyTranscript,
}

impl fmt::Display for VoiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VoiceError::Http(e) => write!(f, "voice box request failed: {e}"),
            VoiceError::Timeout => write!(f, "voice box timed out"),
            VoiceError::BadStatus(s) => write!(f, "voice box returned status {s}"),
            VoiceError::InvalidAudio(why) => write!(f, "voice box returned invalid audio ({why})"),
            VoiceError::EmptyTranscript => write!(f, "voice box returned an empty transcript"),
        }
    }
}

impl std::error::Error for VoiceError {}

fn client_for(cfg: &VoiceConfig) -> Result<reqwest::Client, VoiceError> {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(cfg.timeout_ms.max(1_000)))
        .build()
        .map_err(|e| VoiceError::Http(e.to_string()))
}

fn map_reqwest_err(e: reqwest::Error) -> VoiceError {
    if e.is_timeout() {
        VoiceError::Timeout
    } else {
        VoiceError::Http(e.to_string())
    }
}

pub const MAX_TTS_CHUNK_CHARS: usize = 2000;

/// Strip emoji/symbols/markdown before TTS: audiocpp returns 500 on
/// emoji input (verified 2026-12-19, coffee emoji). Keep letters,
/// digits, whitespace and plain sentence punctuation only.
pub fn sanitize_tts_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_alphanumeric()
            || c.is_whitespace()
            || matches!(
                c,
                '.' | ',' | '!' | '?' | '\'' | '"' | ':' | ';' | '-' | '(' | ')'
            )
        {
            out.push(c);
        } else if !out.ends_with(' ') && !out.is_empty() {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Split text into chunks of at most `max_chars` chars, preferring sentence
/// boundaries, then whitespace, then a hard char-boundary split. No content
/// is dropped (only boundary whitespace is trimmed).
pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let mut chunks = Vec::new();
    let mut rest = text.trim();
    while rest.chars().count() > max_chars {
        let limit: usize = rest
            .char_indices()
            .nth(max_chars)
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let window = &rest[..limit];
        // Last sentence end within window (keep punctuation with chunk).
        let sentence = window
            .char_indices()
            .rev()
            .find(|(_, c)| matches!(c, '.' | '!' | '?' | '\n'))
            .map(|(i, c)| i + c.len_utf8())
            .filter(|&i| i > limit / 3);
        let cut = sentence
            .or_else(|| window.rfind(char::is_whitespace).filter(|&i| i > 0))
            .unwrap_or(limit);
        let (head, tail) = rest.split_at(cut);
        if !head.trim().is_empty() {
            chunks.push(head.trim().to_string());
        }
        rest = tail.trim_start();
    }
    if !rest.is_empty() {
        chunks.push(rest.to_string());
    }
    chunks
}

/// Merge WAV files with identical fmt chunks by concatenating data payloads.
fn merge_wavs(wavs: Vec<Vec<u8>>) -> Result<Vec<u8>, VoiceError> {
    if wavs.len() == 1 {
        return Ok(wavs.into_iter().next().unwrap());
    }
    let parse = |w: &[u8]| -> Result<(Vec<u8>, Vec<u8>), VoiceError> {
        verify_wav(w)?;
        let mut fmt = None;
        let mut data = None;
        let mut pos = 12usize;
        while pos + 8 <= w.len() {
            let id = &w[pos..pos + 4];
            let size = u32::from_le_bytes(w[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let start = pos + 8;
            let end = start.saturating_add(size).min(w.len());
            if id == b"fmt " {
                fmt = Some(w[start..end].to_vec());
            } else if id == b"data" {
                data = Some(w[start..end].to_vec());
            }
            pos = start + size + (size % 2);
        }
        match (fmt, data) {
            (Some(f), Some(d)) => Ok((f, d)),
            _ => Err(VoiceError::InvalidAudio("missing fmt/data chunk for merge")),
        }
    };
    let (fmt, mut data) = parse(&wavs[0])?;
    for w in &wavs[1..] {
        let (f, d) = parse(w)?;
        if f != fmt {
            return Err(VoiceError::InvalidAudio("mismatched fmt chunks"));
        }
        data.extend_from_slice(&d);
    }
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    out.extend_from_slice(&fmt);
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    Ok(out)
}

/// Synthesize `text` via /v1/audio/speech, chunking long text at sentence
/// boundaries and synthesizing sequentially, then merging WAV payloads.
/// Returns raw WAV bytes. WAV magic verified per chunk.
pub async fn speak(
    cfg: &VoiceConfig,
    text: &str,
    voice: Option<&str>,
) -> Result<Vec<u8>, VoiceError> {
    let profile = AgentVoice {
        voice: voice.map(str::to_string),
        ..Default::default()
    };
    speak_with_profile(cfg, text, &profile).await
}

/// Task 430: synthesize with a resolved per-agent profile. Voice preset,
/// rate (OpenAI `speed`), pitch and style all reach the voice box.
pub async fn speak_with_profile(
    cfg: &VoiceConfig,
    text: &str,
    profile: &AgentVoice,
) -> Result<Vec<u8>, VoiceError> {
    let mut wavs = Vec::new();
    for chunk in chunk_text(&sanitize_tts_text(text), MAX_TTS_CHUNK_CHARS) {
        wavs.push(speak_one(cfg, &chunk, profile).await?);
    }
    if wavs.is_empty() {
        return Err(VoiceError::InvalidAudio("empty text"));
    }
    merge_wavs(wavs)
}

/// Build the /v1/audio/speech body for a profile (task 430).
pub fn speech_body(cfg: &VoiceConfig, text: &str, profile: &AgentVoice) -> serde_json::Value {
    let profile = profile.clone().sanitized();
    let mut body = serde_json::json!({
        "model": cfg.tts_model,
        "input": sanitize_tts_text(text),
        "voice": profile.voice.as_deref().unwrap_or(&cfg.default_voice),
        "response_format": "wav",
    });
    if let Some(rate) = profile.rate {
        body["speed"] = serde_json::json!(rate);
    }
    if let Some(pitch) = profile.pitch_semitones {
        body["pitch_semitones"] = serde_json::json!(pitch);
    }
    if let Some(style) = profile.style {
        body["style"] = serde_json::json!(style);
    }
    body
}

async fn speak_one(
    cfg: &VoiceConfig,
    text: &str,
    profile: &AgentVoice,
) -> Result<Vec<u8>, VoiceError> {
    let client = client_for(cfg)?;
    let url = format!("{}/v1/audio/speech", cfg.base_url());
    let body = speech_body(cfg, text, profile);

    let resp = client.post(&url).json(&body).send().await.map_err(|e| {
        warn!("voice speak: request to {url} failed: {e}");
        map_reqwest_err(e)
    })?;
    let status = resp.status();
    if !status.is_success() {
        warn!("voice speak: {url} returned {status}");
        return Err(VoiceError::BadStatus(status.as_u16()));
    }
    let bytes = resp.bytes().await.map_err(|e| {
        warn!("voice speak: reading response body failed: {e}");
        map_reqwest_err(e)
    })?;
    verify_wav(&bytes)?;
    Ok(bytes.to_vec())
}

/// Transcribe audio via /v1/audio/transcriptions (multipart upload).
/// Returns the transcript text. `mime` should match the container
/// (e.g. "audio/wav", "audio/webm"); the server's ASR handles both.
pub async fn transcribe(
    cfg: &VoiceConfig,
    audio: &[u8],
    filename: &str,
    mime: &str,
    language: Option<&str>,
) -> Result<String, VoiceError> {
    let client = client_for(cfg)?;
    let url = format!("{}/v1/audio/transcriptions", cfg.base_url());

    let part = reqwest::multipart::Part::bytes(audio.to_vec())
        .file_name(filename.to_string())
        .mime_str(mime)
        .map_err(|e| VoiceError::Http(format!("bad mime type: {e}")))?;
    let mut form = reqwest::multipart::Form::new().part("file", part);
    if !cfg.stt_model.is_empty() {
        form = form.text("model", cfg.stt_model.clone());
    }
    if let Some(lang) = language {
        form = form.text("language", lang.to_string());
    }

    let resp = client
        .post(&url)
        .multipart(form)
        .send()
        .await
        .map_err(|e| {
            warn!("voice transcribe: request to {url} failed: {e}");
            map_reqwest_err(e)
        })?;
    let status = resp.status();
    if !status.is_success() {
        warn!("voice transcribe: {url} returned {status}");
        return Err(VoiceError::BadStatus(status.as_u16()));
    }
    let v: serde_json::Value = resp.json().await.map_err(|e| {
        warn!("voice transcribe: parsing response failed: {e}");
        map_reqwest_err(e)
    })?;
    let text = v
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        warn!("voice transcribe: {url} returned an empty transcript");
        return Err(VoiceError::EmptyTranscript);
    }
    Ok(text)
}

/// Verify the 12-byte RIFF/WAVE header. Metadata-only errors.
fn verify_wav(bytes: &[u8]) -> Result<(), VoiceError> {
    if bytes.len() < 12 {
        return Err(VoiceError::InvalidAudio("too short for a WAV header"));
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(VoiceError::InvalidAudio("missing RIFF/WAVE magic"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::State, routing::post};
    use std::sync::Arc;

    fn test_cfg(port: u16) -> VoiceConfig {
        VoiceConfig {
            host: "127.0.0.1".into(),
            port,
            timeout_ms: 5_000,
            ..Default::default()
        }
    }

    /// Minimal canned WAV: 12-byte header + 4 payload bytes.
    fn fake_wav() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&[0u8; 4]); // chunk size placeholder
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(&[1, 2, 3, 4]);
        v
    }

    /// Spawn a mock voice box on 127.0.0.1:0; returns the bound port.
    /// The handler asserts the TTS request shape, then serves canned audio.
    async fn mock_tts_server(mode: Arc<str>) -> u16 {
        let app = Router::new().route(
            "/v1/audio/speech",
            post(
                |State(mode): State<Arc<str>>, Json(body): Json<serde_json::Value>| async move {
                    match mode.as_ref() {
                        "ok" => {
                            assert_eq!(body["model"], "supertonic-tts");
                            assert_eq!(body["input"], "hello");
                            assert_eq!(body["voice"], "M1");
                            assert_eq!(body["response_format"], "wav");
                            (
                                axum::http::StatusCode::OK,
                                [(axum::http::header::CONTENT_TYPE, "audio/wav")],
                                fake_wav(),
                            )
                                .into_response()
                        }
                        "bad-json" => (
                            axum::http::StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            br#"{"error":"nope"}"#.to_vec(),
                        )
                            .into_response(),
                        _ => {
                            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
                        }
                    }
                },
            ),
        );
        let app = app.with_state(mode);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    use axum::response::IntoResponse;

    #[tokio::test]
    async fn speak_returns_wav_on_ok() {
        let port = mock_tts_server(Arc::from("ok")).await;
        let out = speak(&test_cfg(port), "hello", None).await.unwrap();
        assert_eq!(out, fake_wav());
    }

    #[tokio::test]
    async fn speak_rejects_non_wav_body() {
        let port = mock_tts_server(Arc::from("bad-json")).await;
        let err = speak(&test_cfg(port), "hello", None).await.unwrap_err();
        assert!(matches!(err, VoiceError::InvalidAudio(_)), "{err}");
    }

    #[tokio::test]
    async fn speak_maps_5xx_to_bad_status() {
        let port = mock_tts_server(Arc::from("boom")).await;
        let err = speak(&test_cfg(port), "hello", None).await.unwrap_err();
        assert!(matches!(err, VoiceError::BadStatus(500)), "{err}");
    }

    #[tokio::test]
    async fn speak_voice_override_reaches_server() {
        let app = Router::new().route(
            "/v1/audio/speech",
            post(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["voice"], "F1");
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "audio/wav")],
                    fake_wav(),
                )
                    .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let out = speak(&test_cfg(port), "hello", Some("F1")).await.unwrap();
        assert_eq!(out, fake_wav());
    }

    #[test]
    fn chunk_text_sentence_boundaries_no_loss() {
        let text = "First sentence here. Second one follows! Third? ".repeat(80);
        let chunks = chunk_text(&text, 200);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.chars().count() <= 200));
        let joined: String = chunks.join(" ");
        assert_eq!(
            joined.split_whitespace().count(),
            text.split_whitespace().count()
        );
    }

    #[test]
    fn chunk_text_hard_splits_long_word_unicode() {
        let text = "é".repeat(250);
        let chunks = chunk_text(&text, 100);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn merge_wavs_concatenates_data() {
        fn wav(data: &[u8]) -> Vec<u8> {
            let fmt = [
                1u8, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x80, 0x3e, 0, 0, 2, 0, 16, 0,
            ];
            let mut v = Vec::new();
            v.extend_from_slice(b"RIFF");
            v.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
            v.extend_from_slice(b"WAVEfmt ");
            v.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
            v.extend_from_slice(&fmt);
            v.extend_from_slice(b"data");
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(data);
            v
        }
        let merged = merge_wavs(vec![wav(&[1, 2]), wav(&[3, 4, 5, 6])]).unwrap();
        assert_eq!(&merged[merged.len() - 6..], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(u32::from_le_bytes(merged[40..44].try_into().unwrap()), 6);
    }

    /// Mock transcriptions endpoint: requires multipart, returns a transcript.
    async fn mock_stt_server() -> u16 {
        let app = Router::new().route(
            "/v1/audio/transcriptions",
            post(|req: axum::extract::Request| async move {
                let ct = req
                    .headers()
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                assert!(
                    ct.starts_with("multipart/form-data"),
                    "expected multipart, got {ct}"
                );
                axum::Json(serde_json::json!({"text": "hello world"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    #[tokio::test]
    async fn transcribe_returns_text() {
        let port = mock_stt_server().await;
        let text = transcribe(&test_cfg(port), &[1, 2, 3], "audio.wav", "audio/wav", None)
            .await
            .unwrap();
        assert_eq!(text, "hello world");
    }

    #[tokio::test]
    async fn transcribe_empty_text_is_error() {
        let app = Router::new().route(
            "/v1/audio/transcriptions",
            post(|| async { axum::Json(serde_json::json!({"text": "  "})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let err = transcribe(&test_cfg(port), &[1, 2, 3], "a.wav", "audio/wav", None)
            .await
            .unwrap_err();
        assert!(matches!(err, VoiceError::EmptyTranscript), "{err}");
    }

    #[test]
    fn verify_wav_accepts_valid_header() {
        assert!(verify_wav(&fake_wav()).is_ok());
    }

    #[test]
    fn verify_wav_rejects_garbage() {
        assert!(verify_wav(b"not audio at all!!!!!!!!").is_err());
        assert!(verify_wav(b"short").is_err());
        assert!(verify_wav(b"RIFF\x00\x00\x00\x00XXXX....").is_err());
    }
    #[test]
    fn sanitize_tts_text_strips_emoji_and_markdown() {
        assert_eq!(
            sanitize_tts_text("Good morning Commander \u{2615}\u{fe0f} **Vera** \u{2600}\u{fe0f}"),
            "Good morning Commander Vera"
        );
        assert_eq!(sanitize_tts_text("Ready, Commander!"), "Ready, Commander!");
        let b = speech_body(
            &VoiceConfig::default(),
            "hi \u{2615}",
            &AgentVoice::default(),
        );
        assert_eq!(b["input"], "hi");
    }
    #[test]
    fn speech_body_carries_agent_profile() {
        let cfg = VoiceConfig::default();
        let profile = AgentVoice {
            voice: Some("M2".into()),
            rate: Some(0.98),
            pitch_semitones: Some(-1.0),
            style: Some("short alert lines".into()),
        };
        let b = speech_body(&cfg, "hi", &profile);
        assert_eq!(b["voice"], "M2");
        assert_eq!(b["speed"], 0.98);
        assert_eq!(b["pitch_semitones"], -1.0);
        assert_eq!(b["style"], "short alert lines");
        let d = speech_body(&cfg, "hi", &AgentVoice::default());
        assert_eq!(d["voice"], "M1");
        assert!(d.get("speed").is_none());
    }
}
