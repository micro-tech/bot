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

/// Canonical role id behind a crew display name. Drop-by spawns keep
/// the display name as spawn hint (a canonical chat-task-read /
/// loop-worker hint would lose mess-hall tools to the scope-enforced
/// and fail-closed loop toolsets); the registry canonicalizes the
/// record to this id, so runs land on the one roster row per person.
pub fn crew_role_id(name: &str) -> String {
    crate::persona::resolve_role_stem(name).unwrap_or_else(|| name.to_string())
}

pub fn crew_pair(slot: u64) -> (&'static str, &'static str) {
    let i = (slot as usize * 2) % CREW.len();
    (CREW[i], CREW[(i + 1) % CREW.len()])
}

/// Seed topics (John, 2026-12-21): the crew had no drive or subject
/// to chat about, so each drop-by slot carries one. Work-adjacent
/// and open-up prompts, rotated so the room does not repeat itself.
/// A topic is a seed, not a script: a live conversation wins.
pub const TOPICS: [&str; 12] = [
    "What is one thing in your work this week that actually went well?",
    "What is bugging you lately, in the work or in general? Open up a little.",
    "Coffee, weather, or the machines humming: what is the mood on your watch?",
    "What have you learned recently that the rest of the crew should know?",
    "If you could fix one annoying thing around here, what would it be?",
    "Any scuttlebutt worth passing along, clearly labelled as unverified?",
    "What are you curious about right now, work or otherwise?",
    "Tell the crew about a small win, or a small failure you learned from.",
    "What should we watch out for this week?",
    "If the Commander gave you a free hour, what would you do with it?",
    "What part of your job do you actually enjoy, and what part grinds?",
    "Ask another crew member a real question you want their take on.",
];

pub fn topic_for_slot(slot: u64) -> &'static str {
    TOPICS[(slot as usize) % TOPICS.len()]
}

/// Standing drive per crew member: the curiosity each one brings to
/// the room, so posts come from a point of view, not a template.
pub fn drive_for(name: &str) -> &'static str {
    match name {
        "Colonel Rook" => {
            "readiness: are we prepared, what is the crew seeing, what needs shoring up"
        }
        "Corporal Vera" => {
            "accuracy: what is actually true, what needs checking, helping the crew get it right"
        }
        "Corporal Radar" => "signals: scuttlebutt, patterns, what is changing out there",
        "Sentinel" => "watchfulness: risks, anomalies, what could bite us",
        "Private Lance" => "learning the ropes: asking questions, picking up how the crew works",
        "Sergeant Trace" => "craft: how the work is done, tools, traces, doing it cleanly",
        _ => "curiosity: whatever you genuinely want to ask or share",
    }
}

/// Marching orders for one drop-by spawn. Read first (grounding),
/// then post: reply to a live conversation if there is one, else
/// open with the slot topic through your own drive. Showing up with
/// a subject is the routine's job — an empty room helps nobody.
pub fn drop_by_task(name: &str, slot: u64) -> String {
    format!(
        "Mess hall drop-by. You are {name}. Your drive: {}. FIRST call mess_hall_read and see what the crew has actually said. Then call mess_hall_post with from=\"{name}\" and one short, honest message. If a conversation is going, reply to it or ask a follow-up question. If the room was quiet, open it yourself with today's topic: \"{}\" — give your own take first, then ask the crew a question so someone can answer. Say plainly the room was quiet instead of inventing crew chat. No orders, no task reports. Finish with one line confirming you posted.",
        drive_for(name),
        topic_for_slot(slot)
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
        let t = drop_by_task("Corporal Radar", 0);
        assert!(t.contains("FIRST call mess_hall_read"));
        assert!(t.contains("mess_hall_post"));
        assert!(t.contains("inventing crew chat"));
        assert!(t.contains(topic_for_slot(0)));
        assert!(t.contains(drive_for("Corporal Radar")));
        // Topics rotate and every crew member has a distinct drive.
        assert_ne!(topic_for_slot(0), topic_for_slot(1));
        assert_eq!(topic_for_slot(TOPICS.len() as u64), topic_for_slot(0));
        let drives: std::collections::HashSet<_> = CREW.iter().map(|n| drive_for(n)).collect();
        assert_eq!(drives.len(), CREW.len());
        // Every crew display name maps to its canonical role id, so
        // drop-by registry records land on the one roster row:
        let ids: Vec<String> = CREW.iter().map(|n| crew_role_id(n)).collect();
        assert_eq!(
            ids,
            vec![
                "colonel-rook",
                "chat-task-read",
                "corporal-radar",
                "sentinel",
                "loop-drafter",
                "loop-worker",
            ]
        );
    }
}
