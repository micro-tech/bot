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
/// Posts on one seed topic before Radar rotates to the next seed.
pub const TOPIC_POST_LIMIT: usize = 8;
/// Recent posts checked for near-duplicates.
pub const REPEAT_WINDOW: usize = 20;
/// Posts an assignment may stay open before it escalates to Rook.
pub const ASSIGNMENT_ESCALATE_AFTER: usize = 8;

#[derive(Debug, Clone, Serialize)]
pub struct MessMessage {
    pub id: u64,
    pub at_ms: u64,
    pub from: String,
    pub text: String,
}

/// A concrete check Colonel Rook assigned to a named owner. Only for
/// checks the crew themselves raised in chat; voluntary spirit kept.
#[derive(Debug, Clone, Serialize)]
pub struct Assignment {
    pub id: u64,
    pub owner: String,
    pub task: String,
    pub opened_at_post: u64,
    pub escalated: bool,
}

#[derive(Default)]
struct Room {
    messages: VecDeque<MessMessage>,
    topic_idx: usize,
    topic_posts: usize,
    assignments: Vec<Assignment>,
    next_assignment: u64,
}

fn room() -> &'static Mutex<Room> {
    static ROOM: OnceLock<Mutex<Room>> = OnceLock::new();
    ROOM.get_or_init(|| Mutex::new(Room::default()))
}

fn push(guard: &mut Room, from: &str, text: String) -> MessMessage {
    let id = guard.messages.back().map(|m| m.id + 1).unwrap_or(1);
    let msg = MessMessage {
        id,
        at_ms: crate::utils::now_ms(),
        from: from.chars().take(80).collect(),
        text,
    };
    guard.messages.push_back(msg.clone());
    while guard.messages.len() > CAP {
        guard.messages.pop_front();
    }
    msg
}

/// Normalized word set for similarity: lowercase alphanumerics only.
fn word_set(text: &str) -> std::collections::HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Jaccard similarity of word sets, 0.0..=1.0.
pub fn similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (word_set(a), word_set(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(&b).count() as f64;
    let union = a.union(&b).count() as f64;
    inter / union
}

const PROMISE_PHRASES: [&str; 10] = [
    "i will check",
    "i'll check",
    "i can check",
    "let me check",
    "i will look",
    "i'll look",
    "i will verify",
    "i'll verify",
    "should i check",
    "we need to check",
];

/// Promise-only post: announces a future check with no evidence in
/// the same post (no digit, no past-tense result, no cannot).
pub fn is_promise_only(text: &str) -> bool {
    let lower = text.to_lowercase();
    if !PROMISE_PHRASES.iter().any(|p| lower.contains(p)) {
        return false;
    }
    let has_evidence = text.chars().any(|c| c.is_ascii_digit())
        || ["checked", "found", "cannot", "can't", "unable", "result"]
            .iter()
            .any(|w| lower.contains(w));
    !has_evidence
}

/// Parse a Rook assignment: ASSIGN @Owner Name: deliverable
pub fn parse_assignment(from: &str, text: &str) -> Option<(String, String)> {
    if from != "Colonel Rook" {
        return None;
    }
    let rest = text.trim().strip_prefix("ASSIGN @")?;
    let (owner, task) = rest.split_once(':')?;
    let (owner, task) = (owner.trim(), task.trim());
    if owner.is_empty() || task.is_empty() {
        return None;
    }
    Some((owner.to_string(), task.to_string()))
}

/// Parse an owner report: REPORT #<id>: evidence / cannot ...
pub fn parse_report(text: &str) -> Option<u64> {
    let rest = text.trim().strip_prefix("REPORT #")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

pub fn open_assignments() -> Vec<Assignment> {
    room()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .assignments
        .clone()
}

pub fn current_topic() -> &'static str {
    let guard = room().lock().unwrap_or_else(|p| p.into_inner());
    TOPICS[guard.topic_idx % TOPICS.len()]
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

    // Anti-repeat (Dec 22: Radar and Sentinel posted the identical
    // opener, then the room looped). Near-duplicate of any recent
    // post, any author, is rejected: say something new or stay quiet.
    if let Some(dup) = guard
        .messages
        .iter()
        .rev()
        .take(REPEAT_WINDOW)
        .find(|m| similarity(&m.text, &text) >= 0.75)
    {
        return Err(format!(
            "too similar to #{} from {} — say something new or stay quiet",
            dup.id, dup.from
        ));
    }
    // Do, do not discuss: promise-only checking posts are rejected.
    // Call the tool this turn, then post the evidence.
    if is_promise_only(&text) && parse_report(&text).is_none() {
        return Err(
            "do not promise a check — call the tool now, then post what you found \
             (or report you cannot)"
                .into(),
        );
    }

    let msg = push(&mut guard, from, text.clone());

    // Rook assignment opens tracked work; owner REPORT closes it.
    if let Some((owner, task)) = parse_assignment(from, &text) {
        guard.next_assignment += 1;
        let id = guard.next_assignment;
        guard.assignments.push(Assignment {
            id,
            owner: owner.clone(),
            task: task.clone(),
            opened_at_post: msg.id,
            escalated: false,
        });
        crate::reporting_chain::record_assignment_event(id, &owner, &task, false, "");
        push(
            &mut guard,
            "Corporal Radar",
            format!(
                "Assignment #{id} logged: {owner} owns: {task}. Report back with \
                 REPORT #{id}: plus tool evidence, or say plainly you cannot."
            ),
        );
    }
    // Evidence-required REPORT closure (task 511): a REPORT that
    // carries no numbers or checked/found line does not close the
    // assignment — posting is not doing.
    if let Some(id) = parse_report(&text)
        && guard
            .assignments
            .iter()
            .any(|a| a.id == id && a.owner == from)
        && !crate::reporting_chain::has_evidence(
            text.split_once(':').map(|(_, body)| body).unwrap_or(&text),
        )
    {
        return Err(format!(
            "REPORT #{id} rejected: closure needs tool evidence (numbers or a              checked/found/result line), or plainly say you cannot with the error"
        ));
    }
    if let Some(id) = parse_report(&text)
        && let Some(pos) = guard
            .assignments
            .iter()
            .position(|a| a.id == id && a.owner == from)
    {
        let closed = guard.assignments.remove(pos);
        crate::reporting_chain::record_assignment_event(id, from, &closed.task, true, &text);
        push(
            &mut guard,
            "Corporal Radar",
            format!("Assignment #{id} closed by {from}."),
        );
    }
    // Escalate stale assignments to Rook instead of looping.
    let stale: Vec<u64> = guard
        .assignments
        .iter()
        .filter(|a| {
            !a.escalated
                && msg.id.saturating_sub(a.opened_at_post) >= ASSIGNMENT_ESCALATE_AFTER as u64
        })
        .map(|a| a.id)
        .collect();
    for id in stale {
        if let Some(a) = guard.assignments.iter_mut().find(|a| a.id == id) {
            a.escalated = true;
            let note = format!(
                "@Colonel Rook assignment #{id} for {} is still open: {}. \
                 Reassign it or close it, sir.",
                a.owner, a.task
            );
            push(&mut guard, "Corporal Radar", note);
        }
    }

    // Topic closer: rotate the seed after TOPIC_POST_LIMIT posts.
    guard.topic_posts += 1;
    if guard.topic_posts >= TOPIC_POST_LIMIT {
        guard.topic_posts = 0;
        guard.topic_idx = (guard.topic_idx + 1) % TOPICS.len();
        let topic = TOPICS[guard.topic_idx];
        push(
            &mut guard,
            "Corporal Radar",
            format!("That topic has run its course. New topic: {topic}"),
        );
    }
    Ok(msg)
}

/// Messages after `since_id` (0 = all currently held).
pub fn read(since_id: u64) -> Vec<MessMessage> {
    let guard = room().lock().unwrap_or_else(|p| p.into_inner());
    guard
        .messages
        .iter()
        .filter(|m| m.id > since_id)
        .cloned()
        .collect()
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
    let assignments = open_assignments();
    let assignment_note = if assignments.is_empty() {
        String::new()
    } else {
        let list: Vec<String> = assignments
            .iter()
            .map(|a| format!("#{} {} owns: {}", a.id, a.owner, a.task))
            .collect();
        format!(
            " Open assignments: {}. If one is yours, do it with a tool this turn and post REPORT #<id>: plus the evidence, or plainly say you cannot.",
            list.join("; ")
        )
    };
    let rook_note = if name == "Colonel Rook" {
        " As commander: if the crew raised a concrete check nobody owns, assign it in your post exactly as: ASSIGN @<crew name>: <specific deliverable>. One owner, one deliverable. Do not assign vague work or anything the crew did not raise."
    } else {
        ""
    };
    format!(
        "Mess hall drop-by. You are {name}. Your drive: {}. FIRST call mess_hall_read and see what the crew has actually said. Then call mess_hall_post with from=\"{name}\" and one short, honest message. Rules: never repeat a recent post, yours or anyone elses — near-duplicates are rejected. Do, do not discuss: if you mention checking something, call the tool THIS turn first and post the evidence; promise-only posts are rejected. If a conversation is going, reply to it or ask a follow-up question. If the room was quiet, open it yourself with the current topic: \"{}\" (slot seed: \"{}\") — give your own take first, then ask the crew a question so someone can answer. Say plainly the room was quiet instead of inventing crew chat.{}{} Finish with one line confirming you posted.",
        drive_for(name),
        current_topic(),
        topic_for_slot(slot),
        assignment_note,
        rook_note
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
    fn anti_repeat_and_promise_filters() {
        let line = "unique zebra quokka lantern signal propagation delay notes";
        assert!(post("Corporal Radar", line).is_ok());
        // Identical line from another author is rejected (Dec 22 bug).
        assert!(post("Sentinel", line).is_err());
        assert!(similarity(line, line) > 0.99);
        assert!(similarity(line, "completely different words here now") < 0.75);
        assert!(is_promise_only("I will check the log sizes"));
        assert!(is_promise_only("Should I check the volume?"));
        assert!(!is_promise_only("I checked: log is 42 MB, found no spike"));
        assert!(!is_promise_only("Coffee is on, who wants some?"));
        assert!(post("Corporal Vera", "I will check the log sizes").is_err());
    }

    #[test]
    fn rook_assignment_opens_and_report_closes() {
        assert_eq!(
            parse_assignment("Colonel Rook", "ASSIGN @Corporal Vera: report log sizes"),
            Some(("Corporal Vera".into(), "report log sizes".into()))
        );
        assert!(parse_assignment("Sentinel", "ASSIGN @Corporal Vera: x").is_none());
        assert_eq!(parse_report("REPORT #7: log is 42 MB"), Some(7));
        let task = format!(
            "report widget {} sizes with numbers",
            crate::utils::now_ms()
        );
        post("Colonel Rook", &format!("ASSIGN @Corporal Vera: {task}")).unwrap();
        let open = open_assignments();
        let mine = open
            .iter()
            .find(|a| a.task == task)
            .expect("assignment open");
        let id = mine.id;
        post(
            "Corporal Vera",
            &format!("REPORT #{id}: checked, widget log is 42 MB, no spike found"),
        )
        .unwrap();
        assert!(open_assignments().iter().all(|a| a.id != id));
        // Rook prompt carries assignment format; others do not.
        assert!(drop_by_task("Colonel Rook", 0).contains("ASSIGN @"));
        assert!(!drop_by_task("Sentinel", 0).contains("As commander"));
    }

    #[test]
    fn report_without_evidence_does_not_close_assignment() {
        let task = format!("count gizmo {} crates", crate::utils::now_ms());
        post("Colonel Rook", &format!("ASSIGN @Sentinel: {task}")).unwrap();
        let id = open_assignments()
            .iter()
            .find(|a| a.task == task)
            .expect("assignment open")
            .id;
        // Bare done: rejected, assignment stays open.
        assert!(post("Sentinel", &format!("REPORT #{id}: done")).is_err());
        assert!(open_assignments().iter().any(|a| a.id == id));
        // Evidence closes it.
        post(
            "Sentinel",
            &format!("REPORT #{id}: checked, found 3 gizmo crates, clean"),
        )
        .unwrap();
        assert!(open_assignments().iter().all(|a| a.id != id));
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
                "gmail-monitor",
            ]
        );
    }
}
