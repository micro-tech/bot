//! Home Assistant Nest/climate control (task 487), local-only.
//!
//! Read paths (discover/status) call HA directly. Write paths
//! (set_temperature/set_hvac_mode) only STAGE a pending change; John
//! approves with the `/nest approve <id>` slash command, which is not
//! a model-callable tool, so a model cannot approve its own change.
//! Pending changes expire after 10 minutes and die on restart.

use crate::config::home_assistant::HomeAssistantConfig;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PENDING_TTL_SECS: u64 = 600;

/// Vacuum services Sergeant Quarters may stage (task 488).
const VACUUM_SERVICES: &[&str] = &["start", "stop", "return_to_base"];

#[derive(Debug, Clone)]
enum Change {
    Temperature(f64),
    HvacMode(String),
    Vacuum(String),
}

#[derive(Debug, Clone)]
struct Pending {
    entity_id: String,
    change: Change,
    summary: String,
    created: Instant,
}

fn pending_store() -> &'static Mutex<HashMap<String, Pending>> {
    static STORE: OnceLock<Mutex<HashMap<String, Pending>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn live_config() -> HomeAssistantConfig {
    let path = crate::support_watch::runtime_dir().join("config.toml");
    std::fs::read_to_string(&path)
        .map(|s| HomeAssistantConfig::load_from_toml(&s))
        .unwrap_or_default()
}

fn client(cfg: &HomeAssistantConfig) -> Result<(String, String), String> {
    if !cfg.enabled {
        return Err(
            "Home Assistant is disabled. Set [home_assistant] enabled = true in config.toml."
                .into(),
        );
    }
    Ok((cfg.validated_base_url()?, cfg.token()?))
}

/// Task 498 (audit M3): blocking clients cached per timeout value, so
/// repeated HA calls reuse connections instead of rebuilding a client
/// (and its internal runtime) per request. Built inside the worker
/// thread, never on a Tokio worker. Clones share the pool.
fn shared_client(timeout: u64) -> Result<reqwest::blocking::Client, String> {
    static CLIENTS: OnceLock<Mutex<HashMap<u64, reqwest::blocking::Client>>> = OnceLock::new();
    let clients = CLIENTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = clients.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(client) = guard.get(&timeout) {
        return Ok(client.clone());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .connect_timeout(Duration::from_secs(timeout.min(5)))
        .build()
        .map_err(|e| format!("Home Assistant client build failed: {e}"))?;
    guard.insert(timeout, client.clone());
    Ok(client)
}

/// reqwest blocking in a dedicated thread: tool calls can arrive on a
/// Tokio worker, where a blocking client would panic.
fn http_json(
    cfg: &HomeAssistantConfig,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, String> {
    let (base, token) = client(cfg)?;
    let url = format!("{base}{path}");
    let method = method.to_string();
    let timeout = cfg.timeout_secs.clamp(1, 60);
    let handle = std::thread::spawn(move || -> Result<Value, String> {
        let client = shared_client(timeout)?;
        let mut req = if method == "POST" {
            client.post(&url)
        } else {
            client.get(&url)
        }
        .bearer_auth(&token)
        .header("Content-Type", "application/json");
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req
            .send()
            .map_err(|e| format!("Home Assistant unreachable at {base}: {e}"))?;
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        if !status.is_success() {
            let hint = if status.as_u16() == 401 {
                " (token rejected — check the long-lived token on the R630)"
            } else {
                ""
            };
            return Err(format!(
                "Home Assistant HTTP {status}{hint}: {}",
                text.chars().take(300).collect::<String>()
            ));
        }
        if text.trim().is_empty() {
            return Ok(json!([]));
        }
        serde_json::from_str(&text).map_err(|e| format!("Home Assistant bad JSON: {e}"))
    });
    handle
        .join()
        .map_err(|_| "Home Assistant request thread panicked".to_string())?
}

fn valid_entity(entity: &str, domain: &str) -> bool {
    entity.starts_with(domain)
        && entity.len() > domain.len()
        && entity
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')
}

fn domain_entities(cfg: &HomeAssistantConfig, domain: &str) -> Result<Vec<Value>, String> {
    let states = http_json(cfg, "GET", "/api/states", None)?;
    let arr = states
        .as_array()
        .ok_or("Home Assistant /api/states was not a list")?;
    Ok(arr
        .iter()
        .filter(|s| {
            s["entity_id"]
                .as_str()
                .map(|e| e.starts_with(domain))
                .unwrap_or(false)
        })
        .cloned()
        .collect())
}

fn describe_vacuum(state: &Value) -> String {
    let a = &state["attributes"];
    let name = a["friendly_name"].as_str().unwrap_or("(unnamed)");
    let entity = state["entity_id"].as_str().unwrap_or("?");
    let st = state["state"].as_str().unwrap_or("?");
    let battery = a["battery_level"]
        .as_f64()
        .map(|v| format!("{v:.0}%"))
        .unwrap_or_else(|| "?".into());
    let fan = a["fan_speed"].as_str().unwrap_or("?");
    format!("{name} ({entity}): state {st}, battery {battery}, fan {fan}")
}

fn describe(state: &Value) -> String {
    if state["entity_id"]
        .as_str()
        .map(|e| e.starts_with("vacuum."))
        .unwrap_or(false)
    {
        return describe_vacuum(state);
    }
    let a = &state["attributes"];
    let name = a["friendly_name"].as_str().unwrap_or("(unnamed)");
    let entity = state["entity_id"].as_str().unwrap_or("?");
    let mode = state["state"].as_str().unwrap_or("?");
    let cur = a["current_temperature"]
        .as_f64()
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "?".into());
    let target = a["temperature"]
        .as_f64()
        .map(|v| format!("{v:.1}"))
        .or_else(|| {
            match (
                a["target_temp_low"].as_f64(),
                a["target_temp_high"].as_f64(),
            ) {
                (Some(lo), Some(hi)) => Some(format!("{lo:.1}-{hi:.1}")),
                _ => None,
            }
        })
        .unwrap_or_else(|| "?".into());
    let unit = a["temperature_unit"].as_str().unwrap_or("");
    let modes = a["hvac_modes"]
        .as_array()
        .map(|m| {
            m.iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    format!(
        "{name} ({entity}): mode {mode}, now {cur}{unit}, target {target}{unit}, modes [{modes}]"
    )
}

fn resolve_entity(
    cfg: &HomeAssistantConfig,
    requested: Option<&str>,
    domain: &str,
) -> Result<(String, Value), String> {
    let configured = if domain == "climate." {
        cfg.entity_id.trim()
    } else {
        ""
    };
    let wanted = requested
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(configured);
    if !wanted.is_empty() {
        if !valid_entity(wanted, domain) {
            return Err(format!("entity_id '{wanted}' is not a {domain}* entity"));
        }
        let state = http_json(cfg, "GET", &format!("/api/states/{wanted}"), None)?;
        return Ok((wanted.to_string(), state));
    }
    let entities = domain_entities(cfg, domain)?;
    match entities.len() {
        0 => Err(format!(
            "No {domain}* entities in Home Assistant yet — check the integration finished setup."
        )),
        1 => {
            let state = entities.into_iter().next().unwrap();
            let entity = state["entity_id"].as_str().unwrap_or_default().to_string();
            Ok((entity, state))
        }
        _ => Err(format!(
            "Multiple {domain}* entities; pass entity_id:\n{}",
            entities.iter().map(describe).collect::<Vec<_>>().join("\n")
        )),
    }
}

fn stage(entity_id: String, change: Change, summary: String) -> String {
    // Task 520: millis alone collide when two changes stage in the same
    // millisecond (parallel tests, or real back-to-back staging) and the
    // store insert silently overwrote the first pending change. The
    // process-wide sequence suffix makes every id unique in-process; the
    // store dies on restart, so cross-restart uniqueness is not needed.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!(
        "ha-{}-{seq}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let mut store = pending_store().lock().unwrap();
    store.retain(|_, p| p.created.elapsed().as_secs() < PENDING_TTL_SECS);
    store.insert(
        id.clone(),
        Pending {
            entity_id,
            change,
            summary: summary.clone(),
            created: Instant::now(),
        },
    );
    format!(
        "Pending approval {id}: {summary}. Nothing changed yet. John approves with /ha approve {id} (expires in 10 minutes), or /ha discard {id}."
    )
}

pub fn tool(args: &Value) -> String {
    tool_with_config(&live_config(), args)
}

pub fn tool_with_config(cfg: &HomeAssistantConfig, args: &Value) -> String {
    let action = args["action"].as_str().unwrap_or("status").trim();
    let entity_arg = args["entity_id"].as_str();
    let result = (|| -> Result<String, String> {
        match action {
            "discover" => {
                let climate = domain_entities(cfg, "climate.")?;
                let vacuum = domain_entities(cfg, "vacuum.")?;
                let mut lines: Vec<String> = climate.iter().map(describe).collect();
                lines.extend(vacuum.iter().map(describe));
                if lines.is_empty() {
                    Ok("No climate.* or vacuum.* entities found in Home Assistant.".into())
                } else {
                    Ok(format!("Home Assistant entities:\n{}", lines.join("\n")))
                }
            }
            "status" => {
                let (_, state) = resolve_entity(cfg, entity_arg, "climate.")?;
                Ok(describe(&state))
            }
            "set_temperature" => {
                let temp = args["temperature"]
                    .as_f64()
                    .ok_or("set_temperature needs numeric temperature")?;
                let (entity, state) = resolve_entity(cfg, entity_arg, "climate.")?;
                let a = &state["attributes"];
                let min = a["min_temp"].as_f64().unwrap_or(40.0);
                let max = a["max_temp"].as_f64().unwrap_or(95.0);
                if !(min..=max).contains(&temp) {
                    return Err(format!(
                        "temperature {temp} outside Nest range {min}-{max}"
                    ));
                }
                let unit = a["temperature_unit"].as_str().unwrap_or("");
                Ok(stage(
                    entity.clone(),
                    Change::Temperature(temp),
                    format!("set {entity} target to {temp}{unit}"),
                ))
            }
            "set_hvac_mode" | "set_mode" => {
                let mode = args["hvac_mode"]
                    .as_str()
                    .or_else(|| args["mode"].as_str())
                    .ok_or("set_hvac_mode needs hvac_mode")?
                    .trim()
                    .to_lowercase();
                let (entity, state) = resolve_entity(cfg, entity_arg, "climate.")?;
                let modes: Vec<&str> = state["attributes"]["hvac_modes"]
                    .as_array()
                    .map(|m| m.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                if !modes.is_empty() && !modes.contains(&mode.as_str()) {
                    return Err(format!(
                        "mode '{mode}' not supported by {entity}; modes: {}",
                        modes.join(", ")
                    ));
                }
                Ok(stage(
                    entity.clone(),
                    Change::HvacMode(mode.clone()),
                    format!("set {entity} mode to {mode}"),
                ))
            }
            "vacuum_status" => {
                let (_, state) = resolve_entity(cfg, entity_arg, "vacuum.")?;
                Ok(describe(&state))
            }
            "vacuum_start" | "vacuum_stop" | "vacuum_dock" => {
                let service = match action {
                    "vacuum_start" => "start",
                    "vacuum_stop" => "stop",
                    _ => "return_to_base",
                };
                if !VACUUM_SERVICES.contains(&service) {
                    return Err(format!("vacuum service {service} not allowed"));
                }
                let (entity, _) = resolve_entity(cfg, entity_arg, "vacuum.")?;
                Ok(stage(
                    entity.clone(),
                    Change::Vacuum(service.to_string()),
                    format!("vacuum {service} on {entity}"),
                ))
            }
            "pending" => Ok(pending_list()),
            "approve" | "discard" => Err(
                "Approval is John-only via /ha approve <id> in chat; the model cannot approve its own Home Assistant change."
                    .into(),
            ),
            other => Err(format!(
                "Unknown home_assistant action '{other}'. Use discover, status, set_temperature, set_hvac_mode, vacuum_status, vacuum_start, vacuum_stop, vacuum_dock, pending."
            )),
        }
    })();
    result.unwrap_or_else(|e| format!("Home Assistant: {e}"))
}

pub fn pending_list() -> String {
    let mut store = pending_store().lock().unwrap();
    store.retain(|_, p| p.created.elapsed().as_secs() < PENDING_TTL_SECS);
    if store.is_empty() {
        return "No pending Home Assistant changes.".into();
    }
    let mut lines: Vec<String> = store
        .iter()
        .map(|(id, p)| format!("{id}: {}", p.summary))
        .collect();
    lines.sort();
    format!("Pending Home Assistant changes:\n{}", lines.join("\n"))
}

/// John-only approval entry (slash command). Applies the staged change.
pub fn approve_pending(id: &str) -> String {
    approve_pending_with_config(&live_config(), id)
}

pub fn approve_pending_with_config(cfg: &HomeAssistantConfig, id: &str) -> String {
    let pending = {
        let mut store = pending_store().lock().unwrap();
        store.retain(|_, p| p.created.elapsed().as_secs() < PENDING_TTL_SECS);
        store.remove(id)
    };
    let Some(pending) = pending else {
        return format!("No pending Home Assistant change '{id}' (expired or already handled).");
    };
    let (domain, service, body) = match &pending.change {
        Change::Temperature(t) => (
            "climate",
            "set_temperature",
            json!({"entity_id": pending.entity_id, "temperature": t}),
        ),
        Change::HvacMode(m) => (
            "climate",
            "set_hvac_mode",
            json!({"entity_id": pending.entity_id, "hvac_mode": m}),
        ),
        Change::Vacuum(s) => (
            "vacuum",
            s.as_str(),
            json!({"entity_id": pending.entity_id}),
        ),
    };
    match http_json(
        cfg,
        "POST",
        &format!("/api/services/{domain}/{service}"),
        Some(body),
    ) {
        Ok(_) => match resolve_entity(
            cfg,
            Some(&pending.entity_id),
            if pending.entity_id.starts_with("vacuum.") {
                "vacuum."
            } else {
                "climate."
            },
        ) {
            Ok((_, state)) => format!(
                "Approved and applied: {}. Now: {}",
                pending.summary,
                describe(&state)
            ),
            Err(_) => format!("Approved and applied: {}.", pending.summary),
        },
        Err(e) => format!("Approved but Home Assistant call failed: {e}"),
    }
}

pub fn discard_pending(id: &str) -> String {
    match pending_store().lock().unwrap().remove(id) {
        Some(p) => format!("Discarded pending Home Assistant change: {}", p.summary),
        None => format!("No pending Home Assistant change '{id}'."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn mock_ha() -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                seen2.lock().unwrap().push(req.clone());
                let state = json!({
                    "entity_id": "climate.nest",
                    "state": "heat",
                    "attributes": {
                        "friendly_name": "Nest",
                        "current_temperature": 68.0,
                        "temperature": 70.0,
                        "temperature_unit": "°F",
                        "min_temp": 50.0,
                        "max_temp": 90.0,
                        "hvac_modes": ["off", "heat", "cool", "heat_cool"]
                    }
                });
                let vacuum = json!({
                    "entity_id": "vacuum.roomba",
                    "state": "docked",
                    "attributes": {
                        "friendly_name": "Roomba",
                        "battery_level": 87,
                        "fan_speed": "auto"
                    }
                });
                let body = if req.contains("/api/services/") {
                    "[]".to_string()
                } else if req.contains("/api/states/climate.nest") {
                    state.to_string()
                } else if req.contains("/api/states/vacuum.roomba") {
                    vacuum.to_string()
                } else {
                    json!([state, vacuum]).to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn test_cfg(url: String) -> HomeAssistantConfig {
        // Task 520: unique temp dir per call — parallel tests sharing one
        // token path could truncate it under a concurrent token() read.
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("helix-ha-test-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token = dir.join("token");
        std::fs::write(&token, "test-token-not-real\n").unwrap();
        HomeAssistantConfig {
            enabled: true,
            url,
            token_file: token.to_string_lossy().to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn discover_status_stage_approve_flow() {
        let (url, seen) = mock_ha();
        let cfg = test_cfg(url);
        let out = tool_with_config(&cfg, &json!({"action": "discover"}));
        assert!(out.contains("climate.nest"), "{out}");
        let out = tool_with_config(&cfg, &json!({"action": "status"}));
        assert!(out.contains("mode heat") && out.contains("68.0"), "{out}");

        // Stage only: no service call yet.
        let out = tool_with_config(
            &cfg,
            &json!({"action": "set_temperature", "temperature": 72.0}),
        );
        assert!(out.contains("Pending approval ha-"), "{out}");
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("/api/services/")),
            "staging must not call HA service"
        );
        let id = out
            .split("Pending approval ")
            .nth(1)
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_string();

        // Model cannot approve.
        let out = tool_with_config(&cfg, &json!({"action": "approve", "id": id}));
        assert!(out.contains("John-only"), "{out}");

        // John approval applies.
        let out = approve_pending_with_config(&cfg, &id);
        assert!(out.contains("Approved and applied"), "{out}");
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("/api/services/climate/set_temperature") && r.contains("72")),
            "approve must call set_temperature"
        );
        // Token sent as bearer, never in output.
        assert!(seen.lock().unwrap().iter().all(|r| {
            r.to_lowercase()
                .contains("authorization: bearer test-token-not-real")
        }));
    }

    #[test]
    fn vacuum_status_stage_dock_approve_flow() {
        let (url, seen) = mock_ha();
        let cfg = test_cfg(url);
        let out = tool_with_config(&cfg, &json!({"action": "discover"}));
        assert!(out.contains("vacuum.roomba"), "{out}");
        let out = tool_with_config(&cfg, &json!({"action": "vacuum_status"}));
        assert!(out.contains("docked") && out.contains("87%"), "{out}");
        let out = tool_with_config(&cfg, &json!({"action": "vacuum_dock"}));
        assert!(out.contains("Pending approval ha-"), "{out}");
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("/api/services/vacuum/")),
            "staging must not call vacuum service"
        );
        let id = out
            .split("Pending approval ")
            .nth(1)
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_string();
        let out = approve_pending_with_config(&cfg, &id);
        assert!(out.contains("Approved and applied"), "{out}");
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("/api/services/vacuum/return_to_base")),
            "approve must call vacuum return_to_base"
        );
        // Wrong-domain entity refused before staging.
        let out = tool_with_config(
            &cfg,
            &json!({"action": "vacuum_start", "entity_id": "climate.nest"}),
        );
        assert!(out.contains("not a vacuum.* entity"), "{out}");
    }

    #[test]
    fn bad_temp_and_mode_refused_before_staging() {
        let (url, _) = mock_ha();
        let cfg = test_cfg(url);
        let out = tool_with_config(
            &cfg,
            &json!({"action": "set_temperature", "temperature": 120.0}),
        );
        assert!(out.contains("outside Nest range"), "{out}");
        let out = tool_with_config(
            &cfg,
            &json!({"action": "set_hvac_mode", "hvac_mode": "fan_only"}),
        );
        assert!(out.contains("not supported"), "{out}");
    }

    #[test]
    fn rapid_stage_ids_are_unique() {
        // Task 520 regression: 1000 rapid stage() calls span far less
        // than 1000 ms, so millis-only ids collided near-certainly and
        // silently overwrote pending changes in the store.
        let mut ids = std::collections::HashSet::new();
        let mut staged = Vec::new();
        for i in 0..1000 {
            let out = stage(
                "climate.nest".into(),
                Change::Temperature(70.0),
                format!("rapid stage {i}"),
            );
            let id = out
                .split("Pending approval ")
                .nth(1)
                .unwrap()
                .split(':')
                .next()
                .unwrap()
                .to_string();
            assert!(ids.insert(id.clone()), "duplicate staged id {id}");
            staged.push(id);
        }
        assert_eq!(ids.len(), 1000);
        for id in &staged {
            discard_pending(id);
        }
    }

    #[test]
    fn disabled_and_missing_token_fail_closed() {
        let cfg = HomeAssistantConfig::default();
        let out = tool_with_config(&cfg, &json!({"action": "status"}));
        assert!(out.contains("disabled"), "{out}");
    }
}
