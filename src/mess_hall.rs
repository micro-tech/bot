//! Agent mess hall: voluntary agent-to-agent chat, in-memory only.
//! John ordered 2026-12-20: a place for the crew to chat among
//! themselves and open up if they want, a UI listen-in window, and
//! NO persistent logging beyond that window. So this is a bounded
//! ring buffer in process memory: nothing is written to disk, and a
//! restart clears the room. Oldest messages fall off past the cap.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

pub const CAP: usize = 200;
pub const MAX_TEXT: usize = 2000;

#[derive(Debug, Clone, Serialize)]
pub struct MessMessage {
    pub id: u64,
    pub at_ms: u64,
    pub from: String,
    pub text: String,
}

fn room() -> &'static Mutex<VecDeque<MessMessage>> {
    static ROOM: OnceLock<Mutex<VecDeque<MessMessage>>> = OnceLock::new();
    ROOM.get_or_init(|| Mutex::new(VecDeque::new()))
}

pub fn post(from: &str, text: &str) -> Result<MessMessage, String> {
    let from = from.trim();
    let text = text.trim();
    if from.is_empty() {
        return Err("mess_hall_post needs your name in from".into());
    }
    if text.is_empty() {
        return Err("mess_hall_post needs non-empty text".into());
    }
    let text: String = text.chars().take(MAX_TEXT).collect();
    let mut guard = room().lock().unwrap_or_else(|p| p.into_inner());
    let id = guard.back().map(|m| m.id + 1).unwrap_or(1);
    let msg = MessMessage {
        id,
        at_ms: crate::utils::now_ms(),
        from: from.chars().take(80).collect(),
        text,
    };
    guard.push_back(msg.clone());
    while guard.len() > CAP {
        guard.pop_front();
    }
    Ok(msg)
}

/// Messages after `since_id` (0 = all currently held).
pub fn read(since_id: u64) -> Vec<MessMessage> {
    let guard = room().lock().unwrap_or_else(|p| p.into_inner());
    guard.iter().filter(|m| m.id > since_id).cloned().collect()
}

pub fn tool_post(args: &serde_json::Value) -> String {
    match post(
        args["from"].as_str().unwrap_or(""),
        args["text"].as_str().unwrap_or(""),
    ) {
        Ok(m) => format!("posted to mess hall as #{}", m.id),
        Err(e) => format!("error: {e}"),
    }
}

pub fn tool_read(args: &serde_json::Value) -> String {
    let since = args["since_id"].as_u64().unwrap_or(0);
    let msgs = read(since);
    if msgs.is_empty() {
        return "mess hall is quiet (no new messages)".into();
    }
    msgs.iter()
        .map(|m| format!("#{} {}: {}", m.id, m.from, m.text))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_read_and_validation() {
        // Shared global room: assert relative behavior, not absolutes.
        assert!(post("", "hi").is_err());
        assert!(post("Vera", "  ").is_err());
        let m = post("Corporal Vera", "coffee is on").unwrap();
        let got = read(m.id - 1);
        assert!(
            got.iter()
                .any(|x| x.id == m.id && x.from == "Corporal Vera")
        );
        assert!(read(m.id).iter().all(|x| x.id > m.id));
    }
}
