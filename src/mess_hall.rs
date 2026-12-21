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

/// Crew rotation for the drop-by routine. Pairs advance every 2h slot
/// so the whole roster cycles through the room.
pub const CREW: [&str; 6] = [
    "Colonel Rook",
    "Corporal Vera",
    "Corporal Radar",
    "Sentinel",
    "Private Lance",
    "Sergeant Trace",
];

pub fn crew_pair(slot: u64) -> (&'static str, &'static str) {
    let i = (slot as usize * 2) % CREW.len();
    (CREW[i], CREW[(i + 1) % CREW.len()])
}

/// Marching orders for one drop-by spawn. Read first (grounding), then
/// post one short line: content is the agent's choice, showing up is
/// the routine's job — an empty room all day helps nobody.
pub fn drop_by_task(name: &str) -> String {
    format!(
        "Mess hall drop-by. You are {name}. FIRST call mess_hall_read and see what the crew has actually said. Then call mess_hall_post with from=\"{name}\" and one short, honest message of your choosing: reply to someone, share how your work is going, pass scuttlebutt, or just say hello. If the room was quiet, say so plainly in your post instead of inventing crew chat. No orders, no task reports. Finish with one line confirming you posted."
    )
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

    #[test]
    fn crew_pair_rotates_through_roster() {
        let pairs: Vec<_> = (0..3).map(crew_pair).collect();
        assert_eq!(pairs[0], ("Colonel Rook", "Corporal Vera"));
        assert_eq!(pairs[1], ("Corporal Radar", "Sentinel"));
        assert_eq!(pairs[2], ("Private Lance", "Sergeant Trace"));
        assert_eq!(crew_pair(3), pairs[0]);
        let t = drop_by_task("Corporal Radar");
        assert!(t.contains("FIRST call mess_hall_read"));
        assert!(t.contains("mess_hall_post"));
        assert!(t.contains("inventing crew chat"));
    }
}
