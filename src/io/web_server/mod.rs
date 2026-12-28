use crate::bus::{Bus, Message};
use crate::config::okf::OkfConfig;
use crate::okf::{OkfLibrarian, api as okf_api};
use crate::utils::error_log_path;
use axum::{
    Router,
    extract::{
        DefaultBodyLimit, Multipart, Path as AxumPath, Query, State, WebSocketUpgrade,
        ws::{Message as WsMessage, WebSocket},
    },
    http::{HeaderMap, StatusCode, Uri, header, uri::Authority},
    middleware,
    response::{Html, IntoResponse, Json},
    routing::{get, post},
};
use axum_server::tls_rustls::RustlsConfig;
use futures_util::{SinkExt, StreamExt};
use log::{info, warn};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
// use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use tokio::sync::broadcast;
use toml;

// Extracted authentication (Task 318)
// All web auth helpers live in `auth` (task 321 dedupe); this module
// re-exports them so existing call sites and tests keep working.
mod auth;
use auth::{
    OkfWriteAuth, REDACTED, constant_time_token_eq, redacted_config_str, require_okf_write_token,
    require_web_token, restore_redacted_config as restore_redacted_text,
};

// ── AppState ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct AppState {
    bus: Arc<Bus>,
    msg_tx: broadcast::Sender<String>,
    config_str: String,
    /// Path of the config file Helix actually loaded at startup (resolved by
    /// main.rs from ./config.toml, /etc/helix/config.toml,
    /// /usr/local/etc/helix/config.toml, first-exists-wins). The web editor
    /// must read and write THIS file — not a hardcoded "config.toml" — or
    /// saves land in the wrong place whenever Helix runs off /etc/helix.
    config_path: String,
    backends_json: String, // JSON array of {id, label, kind}
    logging: LoggingConfig,
    /// Effective web auth token (config `[web] auth_token` or `HELIX_WEB_TOKEN`
    /// env var). Empty = no token configured: mutating endpoints stay open and
    /// a loud warning is logged at startup.
    auth_token: String,
    /// Whether this server is actually serving TLS. The ops update endpoint
    /// receives the operator's sudo password, so it refuses outright on a
    /// plain-HTTP listener — a password must never cross the LAN in clear.
    tls_enabled: bool,
    /// Named routine registry (task 201). Shared with the cron scheduler task
    /// spawned in main.rs — the WS routines API and the scheduler operate on
    /// the same registry, so toggles take effect without a restart.
    routines: Arc<RwLock<crate::cron::registry::RoutineRegistry>>,
    /// In-flight chat requests (task 230): correlation_id -> (backend_id,
    /// sent_at_ms). Inserted when a chat_request leaves the web UI, removed
    /// when the matching llm_output/ollama_response crosses the bridge (or by
    /// the 5-minute TTL sweep if the backend never answers). Drives the
    /// per-backend working/idle indicator in the agent_status snapshot.
    inflight: Arc<Mutex<HashMap<u64, (String, u64)>>>,
    /// M1 (task 391): once-guard for the single bus→broadcast forwarder
    /// (see ensure_web_bus_forwarder). Exactly one forwarder per AppState,
    /// ever — the old code spawned one per WS connection, each subscribing
    /// to the bus and never unsubscribing, so subscribers grew with every
    /// reconnect. The guard is per-AppState (not a process static) because
    /// tests build their own Bus/AppState per test.
    bus_forwarder_once: Arc<std::sync::OnceLock<()>>,
}

impl AppState {
    /// Install the single bus→broadcast forwarder for "web_interface"
    /// (M1, task 391), exactly once per AppState. Called from
    /// start_web_server (production startup) AND from handle_ws (so it
    /// also exists when a Router is built without start_web_server, as
    /// tests do). The subscription is made synchronously inside the
    /// once-guard, before this returns, so a bus publish from handle_ws
    /// later in the same connection cannot race the forwarder's first
    /// poll. The forwarding loop unsubscribes if it ever exits.
    fn ensure_web_bus_forwarder(&self) {
        let bus = self.bus.clone();
        let msg_tx = self.msg_tx.clone();
        let inflight = self.inflight.clone();
        let backends_json = self.backends_json.clone();
        self.bus_forwarder_once.get_or_init(|| {
            let (mut rx, sub_id) = bus.subscribe_with_id("web_interface");
            let bus_for_unsub = bus.clone();
            tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    let (out, dirty) = bridge_out_message(&msg, &inflight);
                    if dirty {
                        let _ = msg_tx.send(build_agent_status(&backends_json, &inflight));
                    }
                    if let Some(out) = out {
                        let _ = msg_tx.send(out);
                    }
                }
                bus_for_unsub.unsubscribe(sub_id);
            });
        });
    }
}

// ── Config structs ────────────────────────────────────────────────────────────
// These are a parse-schema mirror of the canonical config (see crate::config).
// The web server re-parses the raw TOML string to extract only the fields it
// needs; the rest exist so serde accepts the full tables. Canonical config
// access goes through main.rs — do not treat these as a second source of truth.

#[derive(Deserialize)]
struct Config {
    // Schema-only: the web server never reads these tables itself.
    #[allow(dead_code)]
    helix: HelixConfig,
    // Canonical [[backends]] plus deprecated [[ollama]] alias; merged
    // (canonical first, duplicate names keep first) by merged_backends().
    #[serde(default)]
    backends: Vec<OllamaConfig>,
    #[serde(default)]
    ollama: Vec<OllamaConfig>,
    // M2 (task 392): a missing [web] table gets defaults instead of
    // failing the whole parse (which used to silently drop auth_token).
    #[serde(default)]
    web: WebConfig,
    #[allow(dead_code)]
    heartbeat: HeartbeatConfig,
    #[serde(default)]
    logging: LoggingConfig,
}

impl Config {
    /// Canonical [[backends]] first, then deprecated [[ollama]] alias;
    /// duplicate names keep the first entry (mirrors parse_backend_configs).
    fn merged_backends(&self) -> Vec<OllamaConfig> {
        let mut out: Vec<OllamaConfig> = Vec::new();
        for b in self.backends.iter().chain(self.ollama.iter()) {
            if !out.iter().any(|x| x.name == b.name) {
                out.push(b.clone());
            }
        }
        out
    }
}

#[derive(Deserialize)]
#[allow(dead_code)] // schema-only: name is displayed nowhere in the web UI
struct HelixConfig {
    name: String,
}

#[derive(Deserialize, Clone)]
struct OllamaConfig {
    name: String,
    // Tasks 441/447: wire kind + optional display label, mirrored from
    // the canonical [[backends]] entry so the picker names the real source.
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    label: Option<String>,
    // Schema-only: the web UI lists backends by name; url/model are
    // consumed by the agent core, not the web server.
    #[allow(dead_code)]
    url: String,
    #[allow(dead_code)]
    model: String,
}

#[derive(Deserialize)]
struct WebConfig {
    // Schema-only: the bind port arrives via the start_web_server() argument,
    // resolved by main.rs from the live config file — not from this parse.
    // M2 (task 392): a default so a [web] table without `port` still
    // deserializes (needed for the per-section salvage in parse_config).
    #[allow(dead_code)]
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "default_tls_enabled")]
    tls_enabled: bool,
    #[serde(default = "default_cert_path")]
    cert_path: String,
    #[serde(default = "default_key_path")]
    key_path: String,
    /// Address to bind. Defaults to loopback-only; set to "0.0.0.0" (and set an
    /// auth token!) only if the UI must be reachable from the LAN.
    #[serde(default = "default_bind")]
    bind: String,
    /// Shared token required for mutating web endpoints (config/manifest save,
    /// log clears, OKF reload/push). `HELIX_WEB_TOKEN` env var overrides this.
    /// Empty = no auth (startup warns loudly).
    #[serde(default)]
    auth_token: String,
    /// Public base URL advertised in the A2A agent card (M4, task 394).
    /// When set, the card uses this instead of scheme://bind:port — the
    /// bind address (127.0.0.1 / 0.0.0.0) is not a connectable URL and
    /// is not covered by the self-signed cert (which covers localhost).
    /// Empty = derive from bind (loopback/wildcard bind → localhost).
    #[serde(default)]
    public_url: String,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            port: default_port(),
            tls_enabled: true,
            cert_path: default_cert_path(),
            key_path: default_key_path(),
            bind: default_bind(),
            auth_token: String::new(),
            public_url: String::new(),
        }
    }
}

fn default_port() -> u16 {
    8443
}

fn default_bind() -> String {
    "127.0.0.1".to_string()
}

fn default_cert_path() -> String {
    "cert.pem".to_string()
}
fn default_key_path() -> String {
    "key.pem".to_string()
}

// M2 (task 392) fix: bool's serde default is false, but TLS is on by
// default (WebConfig::default sets tls_enabled: true). A [web] table
// that omits tls_enabled must not silently turn TLS off.
fn default_tls_enabled() -> bool {
    true
}

#[derive(Deserialize)]
#[allow(dead_code)] // schema-only: the heartbeat interval is consumed by the
// agent core's scheduler, not the web server
struct HeartbeatConfig {
    interval_seconds: u64,
}

#[derive(Deserialize, Clone)]
struct LoggingConfig {
    #[serde(default = "default_chat_log")]
    chat_log: String,
    #[serde(default = "default_error_log")]
    error_log: String,
    #[serde(default = "default_bus_log")]
    bus_log: String,
    #[serde(default = "default_hartbeat_log")]
    hartbeat_log: String,
}

fn default_chat_log() -> String {
    "logs/chat_log.md".to_string()
}
fn default_error_log() -> String {
    "logs/error_log.md".to_string()
}
fn default_bus_log() -> String {
    "logs/bus_log.md".to_string()
}
fn default_hartbeat_log() -> String {
    "logs/hartbeat_log.md".to_string()
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            chat_log: default_chat_log(),
            error_log: default_error_log(),
            bus_log: default_bus_log(),
            hartbeat_log: default_hartbeat_log(),
        }
    }
}

/// Parse the raw TOML config string into [`Config`].
///
/// M2 (task 392): the old code fell back to hardcoded defaults on ANY
/// parse error — silently dropping `auth_token` (auth off) and forcing
/// `tls_enabled: true`. A typo in an unrelated section (e.g. `[ollama]`)
/// must not disable auth. So:
/// 1. A full-parse failure is logged LOUDLY (stderr + log file), never silent.
/// 2. The `[web]` table is salvaged separately from a `toml::Value`
///    parse, so a bad section elsewhere cannot nuke the web settings.
/// 3. Only when the `[web]` table itself is unusable do we fall back to
///    `WebConfig::default()` — and that fallback is logged too.
fn parse_config(config_str: &str) -> Config {
    match toml::from_str::<Config>(config_str) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!(
                "[web] ERROR: config parse failed ({e}); salvaging [web] per-section — a bad config must never silently disable auth"
            );
            log::error!("config parse failed ({e}); salvaging [web] per-section");
            let web = toml::from_str::<toml::Value>(config_str)
                .ok()
                .and_then(|v| v.get("web").cloned())
                .and_then(|w| w.try_into::<WebConfig>().ok())
                .unwrap_or_else(|| {
                    eprintln!(
                        "[web] ERROR: [web] table unusable too; using defaults (auth_token empty — auth OFF, startup will warn)"
                    );
                    log::error!("[web] table unusable; using WebConfig defaults (auth off)");
                    WebConfig::default()
                });
            Config {
                helix: HelixConfig {
                    name: "Helix".to_string(),
                },
                backends: vec![],
                ollama: vec![],
                web,
                heartbeat: HeartbeatConfig {
                    interval_seconds: 300,
                },
                logging: LoggingConfig::default(),
            }
        }
    }
}

// ── Server entry-point ────────────────────────────────────────────────────────

pub async fn start_web_server(
    bus: Arc<Bus>,
    port: u16,
    config_str: String,
    config_path: String,
    routines: Arc<RwLock<crate::cron::registry::RoutineRegistry>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // main.rs passes "none" when no config file exists anywhere; fall back to
    // the CWD-relative config.toml (previous behavior) rather than writing to
    // a file literally named "none".
    let config_path = if config_path == "none" {
        "config.toml".to_string()
    } else {
        config_path
    };
    // Parse config (with defaults). M2 (task 392): a parse failure must
    // never silently drop auth_token (auth off) — see parse_config.
    let parsed_cfg: Config = parse_config(&config_str);

    let tls_enabled = parsed_cfg.web.tls_enabled;
    let cert_path = &parsed_cfg.web.cert_path;
    let key_path = &parsed_cfg.web.key_path;

    // Effective web auth token: HELIX_WEB_TOKEN env var wins over config file.
    // Empty = no token configured (mutating endpoints stay open; warn loudly).
    let auth_token = std::env::var("HELIX_WEB_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| parsed_cfg.web.auth_token.clone());
    if auth_token.is_empty() {
        log::warn!(
            "No web auth token configured ([web] auth_token or HELIX_WEB_TOKEN env var). \
             Mutating web endpoints (config/manifest save, log clears, OKF reload/push) \
             are unauthenticated — anyone able to reach this server can rewrite them."
        );
    }

    // Bind address: loopback-only by default. Parse defensively.
    let bind_ip: std::net::IpAddr = parsed_cfg.web.bind.parse().unwrap_or_else(|_| {
        log::warn!(
            "Invalid [web] bind address '{}'; falling back to 127.0.0.1",
            parsed_cfg.web.bind
        );
        std::net::IpAddr::from([127, 0, 0, 1])
    });
    if !bind_ip.is_loopback() && auth_token.is_empty() {
        log::warn!(
            "Web server bound to non-loopback address {} with no auth token — \
             LAN clients can rewrite config/manifest. Set [web] auth_token or HELIX_WEB_TOKEN.",
            bind_ip
        );
    }

    // Ensure certificates exist (generate self-signed if missing)
    if tls_enabled {
        ensure_certificates(cert_path, key_path, bind_ip)?;
    }

    // Build backend list (task 426: picker includes Cobble-jr last —
    // see build_backend_list for why the order matters).
    let backend_list = build_backend_list(&parsed_cfg.merged_backends());
    let backends_json = serde_json::to_string(&backend_list).unwrap_or_else(|_| "[]".to_string());

    // ── OKF Librarian setup (MUST happen BEFORE moving config_str into AppState) ──
    // We always mount the routes; handlers gracefully handle disabled state.
    let okf_enabled = toml::from_str::<toml::Value>(&config_str)
        .ok()
        .and_then(|v| v.get("helix")?.get("okf")?.get("enabled")?.as_bool())
        .unwrap_or(false);

    let okf_state: okf_api::OkfState = if okf_enabled {
        let okf_cfg = OkfConfig::load_from_toml(&config_str);
        let mut librarian = OkfLibrarian::new(okf_cfg);

        // Try to load from index file on startup if it exists
        let _ = librarian.reload_from_index_file();

        // Optionally load sample manifest in dev if registry is empty
        if librarian.registry.tool_count() == 0
            && let Ok(sample) = std::fs::read_to_string("okf_sample_manifest.json")
        {
            let _ = librarian.load_manifest_from_json(&sample);
        }

        std::sync::Arc::new(tokio::sync::Mutex::new(librarian))
    } else {
        let disabled_cfg = OkfConfig::default();
        std::sync::Arc::new(tokio::sync::Mutex::new(OkfLibrarian::new(disabled_cfg)))
    };

    // Make the librarian available globally to tools, agents, CPU, and Ollama
    crate::okf::set_global_librarian(okf_state.clone());

    // Start background remote change detection poller (164.1 + 165)
    // Only when OKF is enabled in config. The poller respects auto_reload.
    if okf_enabled {
        let _poller = crate::okf::start_okf_poller();
        if _poller.is_some() {
            info!("[OKF] Background change-detection poller started");
        }
    }

    // OKF routes: read-only endpoints stay open; mutating endpoints
    // (reload / manifest push) require the web token via middleware.
    // /okf/webhook is intentionally left open — it is server-to-server traffic
    // from the configured OKF server and only triggers a reload when
    // auto_reload is enabled. (Revisit if a shared webhook secret is added.)
    let token_state = Arc::new(auth_token.clone());

    // A2A routes (task 190): the Agent Card is public discovery; the JSON-RPC
    // endpoint is a mutating surface, so it requires the web token via the
    // same middleware as the other mutating endpoints. Tasks execute on the
    // same agent loop as ACP (one loop, multiple protocol surfaces).
    let scheme = if tls_enabled { "https" } else { "http" };
    let a2a_base_url = agent_card_base_url(&parsed_cfg.web.public_url, scheme, bind_ip, port);
    let a2a_max_steps = crate::config::acp::AcpConfig::load_from_toml(&config_str).max_steps;
    let a2a_state = crate::a2a::A2aState::new(a2a_base_url, a2a_max_steps);
    let a2a_public = Router::new()
        .route("/.well-known/agent-card.json", get(crate::a2a::agent_card))
        .with_state(a2a_state.clone());
    let a2a_protected = Router::new()
        .route("/a2a", post(crate::a2a::a2a_jsonrpc))
        .route_layer(middleware::from_fn_with_state(
            token_state.clone(),
            require_web_token,
        ))
        .with_state(a2a_state);
    let okf_public = Router::new()
        .route("/okf/status", get(okf_api::okf_status))
        .route("/okf/registry", get(okf_api::okf_registry))
        .route("/okf/health", get(okf_api::okf_health))
        .route("/okf/schema", get(okf_api::okf_schema))
        .route("/okf/webhook", post(okf_api::okf_webhook))
        // v1 read endpoints the fetcher (and grok-cli remote fetch) expect:
        .route("/okf/manifest.json", get(okf_api::okf_manifest_json))
        .route(
            "/okf/bundles/{id}/manifest.json",
            get(okf_api::okf_bundle_manifest),
        )
        .route("/okf/knowledge/{kid}", get(okf_api::okf_knowledge_doc))
        .with_state(okf_state.clone());
    let okf_protected = Router::new()
        .route("/okf/reload", post(okf_api::okf_reload))
        .route("/okf/reload/force", post(okf_api::okf_force_reload))
        .route("/okf/manifest", post(okf_api::okf_push_manifest))
        .route_layer(middleware::from_fn_with_state(
            token_state.clone(),
            require_web_token,
        ))
        .with_state(okf_state.clone());
    // v1 write endpoints (grok-cli targets): accept EITHER the web token
    // (existing middleware posture) OR the OKF auth_token Bearer <redacted> grok-cli
    // sends. Fail-open when neither is configured, matching house posture.
    let okf_write_auth = OkfWriteAuth {
        web_token: Arc::new(auth_token.clone()),
        okf_token: OkfConfig::load_from_toml(&config_str)
            .auth_token
            .unwrap_or_default(),
    };
    let okf_writes = Router::new()
        .route("/okf/traces", post(okf_api::okf_traces))
        .route(
            "/okf/bundles/{bundle}/concepts",
            post(okf_api::okf_push_concept),
        )
        .route_layer(middleware::from_fn_with_state(
            okf_write_auth,
            require_okf_write_token,
        ))
        .with_state(okf_state);

    let state = AppState {
        bus,
        msg_tx: broadcast::channel(100).0,
        config_str,
        config_path,
        backends_json,
        logging: parsed_cfg.logging.clone(),
        auth_token,
        tls_enabled,
        routines,
        inflight: Arc::new(Mutex::new(HashMap::new())),
        bus_forwarder_once: Arc::new(std::sync::OnceLock::new()),
    };

    // Task 230: sub-agent registry → WS status re-broadcast. Installed once
    // here (not per-connection): every registry change (spawn/finish) pushes
    // a fresh agent_status snapshot to all WS clients via the broadcast
    // channel. Read-only status traffic, same auth model as backends/tool_call.
    {
        let listener_state = state.clone();
        crate::agents::subagent_registry::set_status_listener(Arc::new(move || {
            let _ = listener_state
                .msg_tx
                .send(agent_status_snapshot(&listener_state));
        }));
    }

    // M1 (task 391): ONE bus subscription for "web_interface", installed
    // once via the AppState once-guard (not per-connection), fanning out
    // to all WS clients via the broadcast channel. The old code spawned
    // a bus_forward_task per WS connection, each subscribing to the bus
    // and never unsubscribing — subscribers grew with every reconnect
    // (worse on Starlink), and with N tabs each bus message was bridged
    // N times into the broadcast, so every client received it N times.
    // One forwarder: one subscription, one copy per message. The same
    // guard is also consulted by handle_ws, so the forwarder exists even
    // when a Router is built without start_web_server (tests do that).
    state.ensure_web_bus_forwarder();

    // Task 230: reap in-flight entries whose backend never answered (5-minute
    // TTL), so a lost response can't wedge a backend on "working" forever.
    {
        let sweep_state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                let cutoff = get_timestamp().saturating_sub(5 * 60 * 1000);
                let reaped = match sweep_state.inflight.lock() {
                    Ok(mut g) => {
                        let before = g.len();
                        g.retain(|_, (_, sent_at)| *sent_at >= cutoff);
                        before - g.len()
                    }
                    Err(_) => 0,
                };
                if reaped > 0 {
                    log::warn!("agent_status: reaped {} stale in-flight entries", reaped);
                    let _ = sweep_state.msg_tx.send(agent_status_snapshot(&sweep_state));
                }
            }
        });
    }

    // Build Axum router for main app
    // Task 240: mutating / auth-gated endpoints live on a protected sub-router
    // with require_web_token middleware, instead of inline http_token_ok
    // checks in each handler (eliminates the forgotten-check bug class).
    // M4 (task 394): voice uploads are up to 10 MB (MAX_UPLOAD_BYTES in
    // voice_transcribe), but axum's default body limit is 2 MB — a 10 MB
    // upload was rejected before the handler ever ran. The voice routes
    // carry DefaultBodyLimit::max(10 MiB) so the 10 MB limit is reachable.
    // The sub-router merges into `protected` before its route_layer, so
    // the voice endpoints stay behind require_web_token.
    let voice = Router::new()
        .route("/api/voice/speak", post(voice_speak))
        .route("/api/voice/transcribe", post(voice_transcribe))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024));
    // Task 421: generic file upload into uploads/ under the Helix working
    // dir, so files (e.g. bank-statement CSVs) reach the R630 from the web
    // UI instead of SCP. Same 10 MB file limit as voice, same token gate.
    // The layer limit is 10 MiB + 64 KiB of slack for the multipart
    // framing: the layer counts the whole body, so an exact 10 MiB layer
    // would reject a 10 MiB file before the handler's own 10 MB check
    // (413) ever sees it. The handler limit stays authoritative.
    let uploads = Router::new()
        .route("/api/upload", post(file_upload))
        // Task 485: Filing Cabinet storage. Uploads land in the cabinet
        // (finance-2027 for money docs, uploads otherwise); list and
        // download are token-gated like the upload itself.
        .route("/api/cabinet/list", get(cabinet_list))
        .route(
            "/api/cabinet/download/{drawer}/{name}",
            get(cabinet_download),
        )
        // Task 422: file display — structured rendering for the web UI
        // preview card, and raw bytes for image previews. Both token-gated
        // like the upload itself: uploads/ may hold sensitive files (bank
        // statements), so unlike /artifacts/ these are NOT public.
        .route("/api/display", get(display_file_handler))
        .route("/api/uploads/{name}", get(serve_upload))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024 + 64 * 1024));
    let protected = Router::new()
        .route("/logs/chat/clear", post(clear_chat_log))
        .route("/logs/error/clear", post(clear_error_log))
        .route("/ops/update", post(ops_update))
        .route("/ops/update/status", get(ops_update_status))
        .route("/ops/usage", get(ops_usage))
        // Task 259 (SYSADMIN-01): mutating support endpoints, auth-gated.
        .route("/support/approve", post(support_approve))
        .route("/support/send", post(support_send))
        .route("/support/discard", post(support_discard))
        // Tasks 267/268: voice-box proxy endpoints (browser -> Helix ->
        // voice box), auth-gated like the rest of this router.
        .merge(voice)
        // Task 421: file upload, auth-gated like the rest of this router.
        .merge(uploads)
        // Task 275: non-sensitive voice UI knobs (hotkey, autoplay default).
        .route("/api/voice/config", get(voice_config))
        // Tasks 350/355: minimal 2FA affordance — one-shot screenshot +
        // click/type/key for the remote-completable 2FA flow (phone prompt
        // or authenticator code). Token-gated like the other ops endpoints.
        .route("/browser/screenshot", get(browser_screenshot))
        .route("/browser/input", post(browser_input))
        // Task 279: self-improving loop status — token-gated, read-only.
        .route("/self_improve/status", get(self_improve_status))
        // Running-agent status: same live snapshot the WS pushes, over
        // HTTP for scripts/polling. Token-gated (task summaries are
        // operator data, unlike the ungated chat surface).
        .route("/api/agents/status", get(agents_status))
        .route(
            "/api/agents/{role}",
            get(agent_detail).post(agent_persona_save),
        )
        .route("/api/agents/{role}/upgrade", post(agent_persona_upgrade))
        // Mess hall listen-in: token-gated read of the in-memory room.
        .route("/api/mess-hall", get(mess_hall_list))
        .route_layer(middleware::from_fn_with_state(
            token_state.clone(),
            require_web_token,
        ))
        .with_state(state.clone());
    let main_app = Router::new()
        .route("/", get(serve_index))
        // Task 342: vendored mermaid.js for the chat renderer — a static
        // asset of the page, same public posture as `/` itself.
        .route("/mermaid.min.js", get(serve_mermaid))
        .route("/ws", get(ws_handler))
        .route("/logs/chat", get(serve_chat_log))
        .route("/logs/error", get(serve_error_log))
        .route("/logs/bus", get(serve_bus_log))
        .route("/logs/hartbeat", get(serve_hartbeat_log))
        // Task 336: public read-only artifact download (outputs of ungated
        // chat turns, same posture as the /logs/* reads).
        .route("/artifacts/{name}", get(serve_artifact))
        // Task 259 (SYSADMIN-01): read-only support endpoints.
        .route("/support/status", get(support_status))
        .route("/support/drafts", get(support_drafts))
        .merge(protected)
        .with_state(state);

    // Merge OKF routes (they have their own state) with main app.
    // No permissive CORS: the UI is served same-origin from this server, so
    // cross-origin access is not needed. Binding defaults to 127.0.0.1 (see
    // [web] bind) and mutating endpoints require the web token when one is set.
    let app = main_app
        .merge(okf_public)
        .merge(okf_protected)
        .merge(okf_writes)
        .merge(a2a_public)
        .merge(a2a_protected);

    let addr = SocketAddr::new(bind_ip, port);

    if tls_enabled {
        info!("Starting HTTPS Web Server on {}:{}", bind_ip, port);
        info!("Using certificate: {} and key: {}", cert_path, key_path);

        let rustls_config = RustlsConfig::from_pem_file(cert_path, key_path).await?;
        axum_server::bind_rustls(addr, rustls_config)
            .serve(app.into_make_service())
            .await?;
    } else {
        info!("Starting HTTP Web Server on {}:{}", bind_ip, port);
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, app).await?;
    }

    Ok(())
}

// ── Web auth helpers ──────────────────────────────────────────────────────────
// All auth helpers live in `auth` (task 321 dedupe); the ones this module
// uses are imported at the top of this file: constant_time_token_eq,
// require_web_token, OkfWriteAuth, require_okf_write_token. (`http_token_ok`
// is only used by the tests below, via `super::auth`.)

// ── Config redaction (tasks 184, 440) ────────────────────────────────────────
// The full config.toml (API keys, tokens, hosts, paths) must never be pushed
// to WS clients unfiltered — not on connect, not after auth, not as a save
// echo. Every "config" push carries redacted_config_str output. The config
// editor keeps working: the redactor is line-based (comments/formatting
// survive), and config_save restores any ***REDACTED*** placeholders the
// operator left untouched from the on-disk config (restore_redacted_text)
// before validating + writing, refusing the save if a placeholder survives.
// REDACTED, is_secret_key, redacted_config_str and the restore live in
// `auth` (task 321 dedupe; task 440 hardened them) and are imported above.

// ── Helpers ───────────────────────────────────────────────────────────────────

fn get_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ── agent_status snapshot (task 230) ──────────────────────────────────────────
// The web UI left panel renders sub-agent rows and per-backend working/idle
// indicators from this. Sent on every WS connect and re-broadcast on every
// registry change (spawn/finish) and in-flight change (request/response).
// Clients re-render from the snapshot wholesale — no incremental sync state.
fn agent_status_snapshot(state: &AppState) -> String {
    build_agent_status(&state.backends_json, &state.inflight)
}

// ── agent_status builder (task 230) ───────────────────────────────────────────
// Split from agent_status_snapshot so the bridge thread (which only holds the
// pieces, not AppState) can re-broadcast without cloning the whole state.
/// Merge persona-defined agents with registry-only roles into one roster.
/// Each entry carries status, has_persona, history_count and last_task so
/// the left pane needs no separate running/history window.
fn merge_agent_roster(
    persona_agents: &[(String, String, String)],
    subagents: &[Value],
) -> Vec<Value> {
    use std::collections::BTreeMap;
    #[derive(Default)]
    struct Entry {
        name: String,
        has_persona: bool,
        working: bool,
        history_count: usize,
        last_task: String,
        last_started: u64,
        specialty: String,
    }
    let mut map: BTreeMap<String, Entry> = BTreeMap::new();
    // Alias normalized persona name -> persona stem, so a registry run
    // spawned as Corporal Vera merges into chat-task-read instead of
    // showing a second Vera row.
    let mut alias: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (role, name, specialty) in persona_agents {
        if let Some(raw_stem) = crate::persona::sanitize_role(role) {
            // Display-name alias file (corporal-vera.md) beside its
            // canonical role (chat-task-read) is the same agent:
            // fold it into the canonical row, never a second Vera.
            let stem = crate::persona::canonical_role_stem(&raw_stem).to_string();
            if let Some(norm_name) = crate::persona::sanitize_role(name) {
                alias.entry(norm_name).or_insert_with(|| stem.clone());
            }
            // Display name and old-default name both alias to the
            // canonical stem, whatever the persona file calls itself
            // (Private Lance and Loop Drafter are one row).
            if let Some(display) = crate::persona::canonical_display_name(&stem)
                && let Some(norm) = crate::persona::sanitize_role(display)
            {
                alias.entry(norm).or_insert_with(|| stem.clone());
            }
            if let Some((old, _)) = crate::persona::canonical_agent_name(&stem)
                && let Some(norm) = crate::persona::sanitize_role(old)
            {
                alias.entry(norm).or_insert_with(|| stem.clone());
            }
            alias.entry(raw_stem).or_insert_with(|| stem.clone());
            alias.entry(stem.clone()).or_insert_with(|| stem.clone());
            let e = map.entry(stem.clone()).or_default();
            if e.name.is_empty() {
                // Old-default or alias titles display under the
                // canonical name; a user-chosen name is kept.
                let old_default = crate::persona::canonical_agent_name(&stem)
                    .map(|(old, _)| old)
                    .filter(|old| *old == name.as_str());
                let alias_title = crate::persona::sanitize_role(name)
                    .is_some_and(|n| crate::persona::canonical_role_stem(&n) == stem && n != stem);
                e.name = match (old_default, alias_title) {
                    (Some(_), _) | (_, true) => crate::persona::canonical_display_name(&stem)
                        .map(str::to_string)
                        .unwrap_or_else(|| name.clone()),
                    _ => name.clone(),
                };
            }
            if e.specialty.is_empty() && !specialty.is_empty() {
                e.specialty = specialty.clone();
            }
            e.has_persona = true;
        }
    }
    for s in subagents {
        let Some(raw_stem) = s["role_hint"]
            .as_str()
            .and_then(crate::persona::sanitize_role)
        else {
            continue;
        };
        let stem = alias
            .get(&raw_stem)
            .cloned()
            .unwrap_or_else(|| crate::persona::canonical_role_stem(&raw_stem).to_string());
        let e = map.entry(stem.clone()).or_default();
        if e.name.is_empty() {
            e.name = crate::persona::canonical_display_name(&stem)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    stem.split(['-', '_'])
                        .map(|w| {
                            let mut c = w.chars();
                            c.next()
                                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                                .unwrap_or_default()
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                });
        }
        e.history_count += 1;
        if s["status"] == "working" {
            e.working = true;
        }
        let started = s["started_at_ms"].as_u64().unwrap_or(0);
        if started >= e.last_started {
            e.last_started = started;
            e.last_task = s["task_summary"].as_str().unwrap_or("").to_string();
        }
    }
    let mut out: Vec<Value> = map
        .into_iter()
        .map(|(role, e)| {
            json!({
                "role": role, "name": e.name,
                "status": if e.working { "working" } else { "idle" },
                "has_persona": e.has_persona,
                "history_count": e.history_count,
                "last_task": e.last_task,
                "specialty": if e.specialty.is_empty() {
                    crate::persona::specialty_for_role(&role).unwrap_or("")
                } else {
                    &e.specialty
                },
            })
        })
        .collect();
    out.sort_by(|a, b| {
        (b["status"] == "working")
            .cmp(&(a["status"] == "working"))
            .then(a["name"].as_str().cmp(&b["name"].as_str()))
    });
    out
}

fn build_agent_status(
    backends_json: &str,
    inflight: &Arc<Mutex<HashMap<u64, (String, u64)>>>,
) -> String {
    let backends: Vec<Value> = serde_json::from_str(backends_json).unwrap_or_default();
    let working_backends: Vec<String> = inflight
        .lock()
        .map(|g| g.values().map(|(b, _)| b.clone()).collect())
        .unwrap_or_default();
    let backends_out: Vec<Value> = backends
        .iter()
        .map(|b| {
            let id = b["id"].as_str().unwrap_or("");
            json!({
                "id": id,
                "activity": if working_backends.iter().any(|w| w == id) { "working" } else { "idle" },
            })
        })
        .collect();
    let subagents: Vec<Value> = crate::agents::subagent_registry::snapshot()
        .iter()
        .map(crate::agents::subagent_registry::record_to_json)
        .collect();
    // One agent roster: persona files UNION roles seen in the registry
    // (quartermaster, builder, ...). History lives in each agent detail,
    // so there is no separate running-list window in the UI.
    let persona_agents: Vec<(String, String, String)> = crate::persona::list_defined_agents()
        .into_iter()
        .map(|a| (a.role, a.name, a.specialty))
        .collect();
    let defined_agents = merge_agent_roster(&persona_agents, &subagents);
    json!({
        "type": "agent_status",
        "backends": backends_out,
        "subagents": subagents,
        "defined_agents": defined_agents,
    })
    .to_string()
}

// ── Bus → WS message translation (task 230) ────────────────────────────────
// Extracted from the bridge thread below so unit tests can drive it
// directly. Returns (payload, agent_status_dirty): payload is None for
// messages that produce no UI output; dirty is true when an in-flight
// backend entry was retired and the caller should re-broadcast
// agent_status so the working indicator flips promptly.

/// Build the picker backend list (task 426): one entry per `[[backends]]`
/// config entry, then the hardcoded Gemini entry, then Cobble-jr.
/// Cobble-jr is appended LAST on purpose: the empty-`llm` fallback
/// takes the FIRST backend in the list, so only an explicit pick ever
/// dispatches to the hub. Extracted so tests can drive it directly.
fn build_backend_list(ollama: &[OllamaConfig]) -> Vec<serde_json::Value> {
    let mut backend_list = Vec::new();
    for b in ollama {
        let kind = crate::io::ollama::BackendKind::parse(b.kind.as_deref()).unwrap_or_default();
        backend_list.push(serde_json::json!({
            "id":    b.name,
            "label": kind.display_label(&b.name, b.label.as_deref()),
            "kind":  kind.as_str()
        }));
    }
    backend_list.push(serde_json::json!({
        "id":    "gemini",
        "label": "Gemini",
        "kind":  "gemini"
    }));
    backend_list.push(serde_json::json!({
        "id":    crate::cobblejr::PICKER_ID,
        "label": "Cobble jr",
        "kind":  "hub"
    }));
    backend_list
}

/// Route a picker `llm` value to its bus topic (task 426). Pure so
/// tests can drive it directly. "gemini" → "gemini"; "cobble-jr" →
/// "cobblejr" (the dispatch topic — never an Ollama topic and never a
/// silent fallback); "" → the first backend in the list; anything else
/// → "ollama_{llm}".
fn route_llm_to_bus_topic(llm: &str, first_backend_id: &str) -> String {
    if llm == "gemini" {
        "gemini".to_string()
    } else if llm == crate::cobblejr::PICKER_ID {
        crate::cobblejr::BUS_TOPIC.to_string()
    } else if llm.is_empty() {
        format!("ollama_{}", first_backend_id)
    } else {
        format!("ollama_{}", llm)
    }
}

/// Normalize a bus `from` label into the backend name the web UI shows on
/// each chat reply. `"ollama_server"` → `"server"`, `"ollama_desktop"` →
/// `"desktop"`, `"gemini"` → `"gemini"`, `"cobblejr"` → `"cobble-jr"`;
/// anything else (e.g. `"cpu"`) is not a backend, so it reads as `"helix"`.
fn backend_display_name(from: &str) -> &str {
    let name = from.strip_prefix("ollama_").unwrap_or(from);
    match name {
        "server" | "desktop" | "gemini" => name,
        "cobblejr" => "cobble-jr",
        _ => "helix",
    }
}

fn bridge_out_message(
    msg: &Message,
    inflight: &Arc<Mutex<HashMap<u64, (String, u64)>>>,
) -> (Option<String>, bool) {
    // Parse the inner data to check its type field reliably.
    let inner: serde_json::Value = serde_json::from_str(&msg.data).unwrap_or_default();
    let msg_type = inner["type"].as_str().unwrap_or("");

    // A response carrying correlation_id retires the matching in-flight
    // entry, flipping that backend back to idle in the next snapshot.
    let retire_inflight = || -> bool {
        match inner["correlation_id"].as_u64() {
            Some(cid) if cid != 0 => inflight
                .lock()
                .map(|mut g| g.remove(&cid).is_some())
                .unwrap_or(false),
            _ => false,
        }
    };
    let cid = inner["correlation_id"].as_u64().unwrap_or(0);

    // Ultra-defensive text extraction shared by the response arms: always
    // end up with a plain string or give up (None).
    fn extract_text(inner: &serde_json::Value) -> String {
        let mut text = String::new();
        for key in ["msg", "data", "content", "text", "response"] {
            if let Some(s) = inner[key].as_str() {
                text = s.to_string();
                break;
            } else if let Some(v) = inner.get(key) {
                if v.is_string() {
                    text = v.as_str().unwrap_or("").to_string();
                    break;
                } else if v.is_object() {
                    // drill one level
                    if let Some(s) = v["msg"]
                        .as_str()
                        .or_else(|| v["data"].as_str())
                        .or_else(|| v["content"].as_str())
                    {
                        text = s.to_string();
                        break;
                    }
                }
            }
        }
        if text.is_empty() {
            // last resort: if the whole inner is just a string or has a top-level value
            if let Some(s) = inner.as_str() {
                text = s.to_string();
            }
        }
        text
    }

    match msg_type {
        // Task 238: streaming tokens — forwarded as incremental WS messages.
        // The UI appends `token` to the in-progress reply identified by
        // `correlation_id`; the final `llm_output` still delivers the
        // complete text (unchanged contract).
        "chat_token" => {
            let token = inner["token"].as_str().unwrap_or("");
            if token.is_empty() {
                return (None, false);
            }
            (
                Some(
                    json!({ "type": "chat_token", "from": msg.from, "token": token, "correlation_id": cid })
                        .to_string(),
                ),
                false,
            )
        }
        "llm_output" | "llm_response" => {
            let text = extract_text(&inner);
            if text.is_empty() {
                return (None, false);
            }
            let dirty = retire_inflight();
            (
                Some(
                    json!({ "type": "llm_output", "from": msg.from, "backend": backend_display_name(&msg.from), "data": text, "correlation_id": cid, "stats": inner["stats"].clone() })
                        .to_string(),
                ),
                dirty,
            )
        }
        "ollama_response" => {
            let text = extract_text(&inner);
            if text.is_empty() {
                return (None, false);
            }
            let from = inner["llm"].as_str().unwrap_or(&msg.from).to_string();
            let dirty = retire_inflight();
            (
                Some(
                    json!({ "type": "ollama_response", "from": from, "backend": backend_display_name(&from), "data": text, "correlation_id": cid, "stats": inner["stats"].clone() })
                        .to_string(),
                ),
                dirty,
            )
        }
        // Task 337: artifact cards. Well-formed (has url) -> forward with
        // backend label stamped; malformed (empty url) -> drop, mirroring
        // the llm_output rule. No in-flight retire (artifacts carry no
        // correlation_id).
        "artifact" => {
            let url = inner["url"].as_str().unwrap_or("");
            if url.is_empty() {
                return (None, false);
            }
            (
                Some(
                    json!({ "type": "artifact", "from": msg.from, "backend": backend_display_name(&msg.from), "url": url, "kind": inner["kind"].as_str().unwrap_or(""), "title": inner["title"].as_str().unwrap_or("Artifact") })
                        .to_string(),
                ),
                false,
            )
        }
        // Well-formed UI messages — forward as-is (including errors so they are visible)
        "user_msg" | "config" | "manifest" | "config_status" | "manifest_status" | "log"
        | "error" | "warning" | "tool_call" | "heartbeat_status" | "heartbeat_missed"
        | "subagent_event" => (Some(msg.data.clone()), false),
        _ => {
            // Unknown — wrap so nothing is silently dropped
            (
                Some(
                    json!({
                        "type": "bus_msg",
                        "to": msg.to,
                        "from": msg.from,
                        "data": msg.data,
                        "timestamp": msg.timestamp
                    })
                    .to_string(),
                ),
                false,
            )
        }
    }
}

async fn handle_ws(socket: WebSocket, state: AppState) {
    // M1 (task 391): make sure the single bus→broadcast forwarder is
    // running. In production start_web_server already installed it, but
    // a Router built without start_web_server (tests) would otherwise
    // have no forwarder, and the bus replies handle_ws publishes (e.g.
    // config_status errors) would never reach the client.
    state.ensure_web_bus_forwarder();

    let (mut ws_sender, mut ws_receiver) = socket.split();

    // Subscribe to the CPU→Web broadcast channel
    let mut recv = state.msg_tx.subscribe();

    // 1. Send current config (redacted — raw secrets are never pushed to clients)
    let config_msg = json!({
        "type": "config",
        "data": redacted_config_str(&state.config_str)
    })
    .to_string();
    let _ = ws_sender.send(WsMessage::Text(config_msg.into())).await;

    // 2. Send system manifest
    let manifest_path = "system_manifest.md";
    if !Path::new(manifest_path).exists() {
        fs::write(
            manifest_path,
            "# System Manifest\n\nWelcome to the Helix system.\n\nEdit this file to configure behaviour.\n",
        )
        .ok();
    }
    let manifest = fs::read_to_string(manifest_path).unwrap_or_default();
    let manifest_msg = json!({
        "type": "manifest",
        "data": manifest
    })
    .to_string();
    let _ = ws_sender.send(WsMessage::Text(manifest_msg.into())).await;

    // 3. Send backends list so the UI can build LLM selector buttons
    let backends_msg = serde_json::json!({
        "type": "backends",
        "backends": serde_json::from_str::<serde_json::Value>(&state.backends_json)
            .unwrap_or(serde_json::Value::Array(vec![]))
    })
    .to_string();
    let _ = ws_sender.send(WsMessage::Text(backends_msg.into())).await;

    // 3b. Send agent_status snapshot (task 230): per-backend working/idle
    // indicators plus the live sub-agent list, so the UI is correct from
    // the first paint without waiting for an event.
    let _ = ws_sender
        .send(WsMessage::Text(agent_status_snapshot(&state).into()))
        .await;

    // 4. Send a test log entry to confirm the WS pipe is working
    let test_log_msg = json!({
        "type": "log",
        "level": "info",
        "msg": "WebSocket connection established"
    })
    .to_string();
    let _ = state.msg_tx.send(test_log_msg);

    // Per-connection reply channel: for messages that must reach ONLY this
    // client (auth replies, the config re-push). The broadcast channel
    // carries public traffic; secrets never go on it — every connection
    // subscribes to broadcast, so anything sent there leaks to all clients.
    let (direct_tx, mut direct_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    // 5. Task: forward broadcast + per-connection messages → WebSocket
    let recv_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = recv.recv() => {
                    let message_str = match msg {
                        Ok(m) => m,
                        Err(_) => break,
                    };
                    if ws_sender
                        .send(WsMessage::Text(message_str.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                direct = direct_rx.recv() => {
                    let message_str = match direct {
                        Some(m) => m,
                        // Sender dropped — the connection is going away.
                        None => break,
                    };
                    if ws_sender
                        .send(WsMessage::Text(message_str.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    // 6. Bus → WebSocket forwarder: M1 (task 391) moved this to a SINGLE
    // forwarder installed once at startup (start_web_server), which bridges
    // bus "web_interface" messages into the broadcast channel. The old
    // per-connection forwarder subscribed to the bus on every WS connect
    // and never unsubscribed (leaked subscribers), and bridged each bus
    // message once per connection (N tabs = N copies). WS clients now
    // receive bus traffic through their broadcast subscription (step 5's
    // `recv`), with no per-connection bus subscription at all.

    // 7. No longer needed — CPU already publishes to "web_interface" which
    //    the bus_forward_task above now correctly handles.
    let cpu_forward_task = tokio::spawn(async move { /* no-op */ });

    // 6. Main loop: WebSocket messages → Bus
    //
    // `authed` tracks whether this connection presented the web token.
    // Mutating messages (routine CRUD, config_save, manifest_save,
    // slash_cmd) are rejected until the client sends
    // {"type":"auth","token":"..."}. When no token is configured the
    // endpoints stay open (startup warns loudly about this). `chat` is
    // deliberately NOT gated — that is a product decision. The upgrade
    // itself is Origin-checked in ws_handler (task 369): only this
    // server's own origin — or a non-browser client with no Origin —
    // gets a socket.
    let mut authed = false;
    while let Some(msg) = ws_receiver.next().await {
        let msg = match msg {
            Ok(m) => m,
            Err(_) => break,
        };

        if let WsMessage::Text(text_bytes) = msg {
            let text = text_bytes.to_string();

            if let Ok(json_val) = serde_json::from_str::<Value>(&text)
                && let Some(msg_type) = json_val["type"].as_str()
            {
                match msg_type {
                    // ── Auth: present the web token ──────────────────────
                    // Client sends {"type":"auth","token":"..."}. On success
                    // the connection is marked authenticated and the config
                    // is re-pushed for the editor — still REDACTED (task
                    // 440): auth gates writes, it never unredacts secrets
                    // into the browser. The editor saves placeholders back
                    // and config_save restores real values from disk.
                    "auth" => {
                        let tok = json_val["token"].as_str().unwrap_or("");
                        if !state.auth_token.is_empty()
                            && constant_time_token_eq(tok, &state.auth_token)
                        {
                            authed = true;
                            // Replies go on the per-connection channel, NEVER
                            // the broadcast channel — every WS client receives
                            // broadcast, including unauthenticated ones.
                            let ok_msg = json!({
                                "type": "auth_status",
                                "status": "ok",
                            })
                            .to_string();
                            let _ = direct_tx.send(ok_msg);
                            let config_msg = json!({
                                "type": "config",
                                "data": redacted_config_str(&state.config_str)
                            })
                            .to_string();
                            let _ = direct_tx.send(config_msg);
                        } else {
                            let err_msg = json!({
                                "type": "auth_status",
                                "status": "error",
                                "msg": "invalid token (or no token configured on the server)",
                            })
                            .to_string();
                            let _ = direct_tx.send(err_msg);
                        }
                    }

                    // ── Heartbeat status: read the beat file, reply direct ──
                    // Task 200. The UI asks {type:"heartbeat_status"}; we read
                    // heartbeat.md (written by the tick loop) and answer on
                    // the per-connection channel, like auth replies.
                    "heartbeat_status" => {
                        let reply = match read_heartbeat_status(&state.config_path) {
                            Some((tick, timestamp, uptime_secs, errors)) => {
                                // last_beat_ms_ago from the file mtime.
                                let last_beat_ms_ago =
                                    std::fs::metadata(resolve_log_path(&state.config_path, "heartbeat.md"))
                                        .and_then(|m| m.modified())
                                        .ok()
                                        .and_then(|mtime| {
                                            std::time::SystemTime::now()
                                                .duration_since(mtime)
                                                .ok()
                                        })
                                        .map(|d| d.as_millis() as u64)
                                        .unwrap_or(u64::MAX);
                                json!({
                                    "type": "heartbeat_status",
                                    "tick": tick,
                                    "timestamp": timestamp,
                                    "last_beat_ms_ago": last_beat_ms_ago,
                                    "uptime_secs": uptime_secs,
                                    "errors": errors,
                                })
                                .to_string()
                            }
                            None => json!({
                                "type": "heartbeat_status",
                                "status": "no_beats_yet",
                                "msg": "heartbeat.md not found — the tick loop may not have beaten yet",
                            })
                            .to_string(),
                        };
                        let _ = direct_tx.send(reply);
                    }

                    // ── Routines: task 197's contract, backed by the real ──
                    // registry (task 201). UI sends {"type":"routines_list"};
                    // we reply {"type":"routines", routines:[...]} on the
                    // per-connection channel.
                    "routines_list" => {
                        let reg = state.routines.read().await;
                        let routines: Vec<Value> = reg
                            .list()
                            .iter()
                            .map(|r| {
                                let sched_text = crate::cron::registry::parse_schedule(&r.schedule)
                                    .map(crate::cron::registry::schedule_display)
                                    .unwrap_or_else(|_| r.schedule.clone());
                                json!({
                                    "id": r.id,
                                    "name": r.name,
                                    "schedule": sched_text,
                                    // Task 220: canonical form for round-trip
                                    // editing ("daily HH:MM" / "every <n>s|m|h|d").
                                    "schedule_raw": r.schedule,
                                    "enabled": r.enabled,
                                    // Task 216: agent job payload (empty for legacy routines).
                                    "agent_role": r.agent_role,
                                    "task": r.task,
                                    "backend": r.backend,
                                })
                            })
                            .collect();
                        let reply = json!({
                            "type": "routines",
                            "routines": routines,
                        })
                        .to_string();
                        let _ = direct_tx.send(reply);
                    }

                    // UI sends {"type":"routine_toggle", id, enabled}; we
                    // persist and confirm {"type":"routine_status",
                    // id, enabled, ok}.
                    "routine_toggle" => {
                        // Task 313: mutating arm — same gate as config_save.
                        if !state.auth_token.is_empty() && !authed {
                            warn!("routine_toggle: unauthenticated attempt rejected");
                            let reply = json!({
                                "type": "routine_status",
                                "id": json_val["id"].as_str().unwrap_or(""),
                                "enabled": json_val["enabled"].as_bool().unwrap_or(false),
                                "ok": false,
                                "msg": "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                            })
                            .to_string();
                            let _ = direct_tx.send(reply);
                            continue;
                        }
                        let id = json_val["id"].as_str().unwrap_or("").to_string();
                        let enabled = json_val["enabled"].as_bool().unwrap_or(false);
                        let mut reg = state.routines.write().await;
                        let reply = match reg.set_enabled(&id, enabled) {
                            Some(r) => json!({
                                "type": "routine_status",
                                "id": r.id,
                                "enabled": r.enabled,
                                "ok": true,
                            })
                            .to_string(),
                            None => json!({
                                "type": "routine_status",
                                "id": id,
                                "enabled": enabled,
                                "ok": false,
                                "msg": "unknown routine id",
                            })
                            .to_string(),
                        };
                        let _ = direct_tx.send(reply);
                    }

                    // ── Task 220: routine CRUD for the editor UI ──────────
                    // UI sends {"type":"routine_create", name, schedule,
                    // agent_role, task, backend, enabled}; we validate and
                    // reply {"type":"routine_saved", id, ok} (ok:false with
                    // msg on bad schedule/backend/name).
                    "routine_create" => {
                        // Task 313: mutating arm — same gate as config_save.
                        if !state.auth_token.is_empty() && !authed {
                            warn!("routine_create: unauthenticated attempt rejected");
                            let reply = json!({
                                "type": "routine_saved",
                                "id": "",
                                "ok": false,
                                "msg": "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                            })
                            .to_string();
                            let _ = direct_tx.send(reply);
                            continue;
                        }
                        let name = json_val["name"].as_str().unwrap_or("").to_string();
                        let schedule = json_val["schedule"].as_str().unwrap_or("").to_string();
                        let agent_role = json_val["agent_role"].as_str().unwrap_or("").to_string();
                        let task = json_val["task"].as_str().unwrap_or("").to_string();
                        let backend = json_val["backend"].as_str().unwrap_or("auto").to_string();
                        let enabled = json_val["enabled"].as_bool().unwrap_or(true);
                        let mut reg = state.routines.write().await;
                        let reply = match reg.add(
                            &name,
                            &schedule,
                            &agent_role,
                            &task,
                            &backend,
                            enabled,
                        ) {
                            Ok(r) => json!({
                                "type": "routine_saved",
                                "id": r.id,
                                "ok": true,
                            })
                            .to_string(),
                            Err(msg) => json!({
                                "type": "routine_saved",
                                "id": "",
                                "ok": false,
                                "msg": msg,
                            })
                            .to_string(),
                        };
                        let _ = direct_tx.send(reply);
                    }

                    // UI sends {"type":"routine_update", id, ...same fields};
                    // absent fields are left unchanged.
                    "routine_update" => {
                        // Task 313: mutating arm — same gate as config_save.
                        if !state.auth_token.is_empty() && !authed {
                            warn!("routine_update: unauthenticated attempt rejected");
                            let reply = json!({
                                "type": "routine_saved",
                                "id": json_val["id"].as_str().unwrap_or(""),
                                "ok": false,
                                "msg": "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                            })
                            .to_string();
                            let _ = direct_tx.send(reply);
                            continue;
                        }
                        let id = json_val["id"].as_str().unwrap_or("").to_string();
                        let opt = |k: &str| json_val.get(k).and_then(|v| v.as_str());
                        let enabled = json_val.get("enabled").and_then(|v| v.as_bool());
                        let mut reg = state.routines.write().await;
                        let reply = match reg.update(
                            &id,
                            crate::cron::registry::RoutineUpdate {
                                name: opt("name"),
                                schedule: opt("schedule"),
                                agent_role: opt("agent_role"),
                                task: opt("task"),
                                backend: opt("backend"),
                                enabled,
                            },
                        ) {
                            Ok(r) => json!({
                                "type": "routine_saved",
                                "id": r.id,
                                "ok": true,
                            })
                            .to_string(),
                            Err(msg) => json!({
                                "type": "routine_saved",
                                "id": id,
                                "ok": false,
                                "msg": msg,
                            })
                            .to_string(),
                        };
                        let _ = direct_tx.send(reply);
                    }

                    // UI sends {"type":"routine_delete", id}; we confirm
                    // {"type":"routine_status", id, ok}.
                    "routine_delete" => {
                        // Task 313: mutating arm — same gate as config_save.
                        if !state.auth_token.is_empty() && !authed {
                            warn!("routine_delete: unauthenticated attempt rejected");
                            let reply = json!({
                                "type": "routine_status",
                                "id": json_val["id"].as_str().unwrap_or(""),
                                "ok": false,
                                "msg": "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                            })
                            .to_string();
                            let _ = direct_tx.send(reply);
                            continue;
                        }
                        let id = json_val["id"].as_str().unwrap_or("").to_string();
                        let mut reg = state.routines.write().await;
                        let ok = reg.remove(&id);
                        let reply = json!({
                            "type": "routine_status",
                            "id": id,
                            "ok": ok,
                        })
                        .to_string();
                        let _ = direct_tx.send(reply);
                    }

                    // ── Chat: LLM-aware routing ──────────────────────────
                    "chat" => {
                        let chat_msg = json_val["msg"].as_str().unwrap_or("").to_string();
                        if chat_msg.is_empty() {
                            continue;
                        }
                        // Task 446: a known slash command typed in chat is
                        // a system command, never a model prompt — /emotion
                        // must report real state or unavailable, not let
                        // the LLM invent one. Same auth gate as slash_cmd.
                        if let Some(cmd) = normalize_slash_command(&chat_msg) {
                            let result = if !state.auth_token.is_empty() && !authed {
                                warn!("slash_cmd via chat: unauthenticated attempt rejected");
                                "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                                    .to_string()
                            } else {
                                handle_slash_command(&cmd)
                            };
                            let msg_out = serde_json::json!({
                                "type": "user_msg",
                                "from": "You",
                                "data": cmd
                            })
                            .to_string();
                            let _ = state.msg_tx.send(msg_out);
                            let reply = serde_json::json!({
                                "type": "ollama_response",
                                "llm": "system",
                                "msg": result
                            })
                            .to_string();
                            let bus_msg = crate::bus::Message {
                                to: "web_interface".to_string(),
                                from: "system".to_string(),
                                data: reply,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);
                            continue;
                        }

                        // Write to chat log (respect config)
                        let chat_log_path = &state.logging.chat_log;
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(chat_log_path)
                        {
                            use std::io::Write;
                            let _ = writeln!(
                                f,
                                "[{}] User: {}",
                                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                                chat_msg
                            );
                        }

                        let llm = json_val["llm"].as_str().unwrap_or("").to_string();
                        // Task 265 (secrets): chat text can contain pasted
                        // secrets — log the backend + length, never content.
                        info!(
                            "Chat request received | llm='{}' | msg_len={}",
                            llm,
                            chat_msg.len()
                        );
                        // Task 265: server diagnostic → log::, not println!.
                        info!(
                            "[WEB] Chat received: llm='{}' msg_len={}",
                            llm,
                            chat_msg.len()
                        );

                        let bus_dest = {
                            let backends: serde_json::Value =
                                serde_json::from_str(&state.backends_json)
                                    .unwrap_or(serde_json::Value::Array(vec![]));
                            let first_id = backends[0]["id"].as_str().unwrap_or("server");
                            route_llm_to_bus_topic(&llm, first_id)
                        };

                        // Task 230: mark this backend working until its response
                        // crosses the bridge (or the TTL sweep reaps it). The
                        // ms-timestamp key is bumped on the unlikely collision
                        // so in-flight keys stay unique.
                        // Task 426: the activity check compares this id
                        // against the backends list, whose cobble-jr entry
                        // is "cobble-jr" — not the bus topic "cobblejr".
                        let backend_id = if bus_dest == crate::cobblejr::BUS_TOPIC {
                            crate::cobblejr::PICKER_ID.to_string()
                        } else {
                            bus_dest
                                .strip_prefix("ollama_")
                                .unwrap_or(&bus_dest)
                                .to_string()
                        };
                        let mut correlation_id = get_timestamp();
                        {
                            // Task 239: recover from a poisoned mutex instead of
                            // panicking the request handler.
                            let mut guard =
                                state.inflight.lock().unwrap_or_else(|e| e.into_inner());
                            while guard.contains_key(&correlation_id) {
                                correlation_id = correlation_id.wrapping_add(1);
                            }
                            guard.insert(correlation_id, (backend_id, get_timestamp()));
                        }
                        let _ = state.msg_tx.send(agent_status_snapshot(&state));

                        log::debug!("[WEB] === SENDING BUS MESSAGE ===");
                        log::debug!("[WEB]   to: {}", bus_dest);
                        log::debug!("[WEB]   from: web_interface");
                        log::debug!("[WEB]   type: chat_request");
                        log::debug!(
                            "[WEB]   prompt preview: {}",
                            crate::utils::truncate_str(&chat_msg, 100)
                        );

                        log::debug!("[WEB]   to: {}", bus_dest);

                        let bus_msg = Message {
                            to: bus_dest.clone(),
                            from: "web_interface".to_string(),
                            data: json!({
                                "type": "chat_request",
                                // Task 446: emotion pre-process hook.
                                "prompt": crate::emotion::observe_and_inject(&chat_msg),
                                "correlation_id": correlation_id,
                            })
                            .to_string(),
                            timestamp: correlation_id,
                        };
                        log::debug!("[WEB] Publishing bus message now...");
                        let _ = state.bus.publish(bus_msg);

                        log::debug!(
                            "[WEB] Routing to bus_dest='{}'  (llm was '{}')",
                            bus_dest,
                            llm
                        );
                        info!("Routing chat to bus destination: {}", bus_dest);
                        log::debug!(
                            "[WEB] Bus publish done for correlation_id={}",
                            correlation_id
                        );

                        // Echo user message back to UI
                        let echo_msg = json!({
                            "type": "user_msg",
                            "from": "You",
                            "data": chat_msg
                        })
                        .to_string();
                        let _ = state.msg_tx.send(echo_msg);
                    }

                    // ── Config save ──────────────────────────────────────
                    // Privileged write: requires the web token when one is
                    // configured (see the "auth" message above).
                    "config_save" => {
                        if !state.auth_token.is_empty() && !authed {
                            // Task 265: an unauthenticated save attempt is a
                            // security event — log it server-side, not just
                            // in the UI reply the attacker may never read.
                            warn!("config_save: unauthenticated save attempt rejected");
                            let error_msg = json!({
                                "type": "config_status",
                                "status": "error",
                                "msg": "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                            })
                            .to_string();
                            let bus_msg = Message {
                                to: "web_interface".to_string(),
                                from: "config".to_string(),
                                data: error_msg,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);
                            continue;
                        }
                        let new_config_str = json_val["data"].as_str().unwrap_or("");

                        // The UI was shown the redacted config; restore any
                        // ***REDACTED*** placeholders the operator left
                        // untouched from the on-disk config, so a save never
                        // clobbers real secrets with the placeholder text.
                        // Formatting and comments are preserved (textual merge).
                        // The merge base must be the LIVE config file (the one
                        // Helix loaded), not a hardcoded path — otherwise a
                        // save restores secrets from the wrong file.
                        let disk_config = match fs::read_to_string(&state.config_path) {
                            Ok(s) => s,
                            Err(e) => {
                                // Task 265: a failed merge-base read used to
                                // silently degrade to an empty base. The
                                // REDACTED fail-safe below still refuses
                                // the write, so no secret is clobbered —
                                // but log why the save is about to fail.
                                warn!(
                                    "config_save: cannot read merge base {}: {e}",
                                    state.config_path
                                );
                                String::new()
                            }
                        };
                        let merged_config_str = restore_redacted_text(&disk_config, new_config_str);

                        // Fail-safe: if any placeholder survived the restore
                        // (e.g. the key moved sections), refuse to write
                        // rather than persist the placeholder as a secret.
                        if merged_config_str.contains(REDACTED) {
                            // Task 265: a refused save is a journal event,
                            // not just a UI toast the operator might miss.
                            warn!(
                                "config_save: refused, placeholders survived the restore; save not written"
                            );
                            let error_msg = json!({
                                "type": "config_status",
                                "status": "error",
                                "msg": "Config still contains ***REDACTED*** placeholders that could not be matched to the on-disk config. Replace them with real values and save again."
                            })
                            .to_string();
                            let bus_msg = Message {
                                to: "web_interface".to_string(),
                                from: "config".to_string(),
                                data: error_msg,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);
                            continue;
                        }

                        // Task 265 (secrets): do NOT log the parse error —
                        // its Display echoes the offending config line,
                        // which may hold a secret (the merged string has
                        // real values restored).
                        let parse_result = toml::from_str::<Config>(&merged_config_str);
                        if parse_result.is_err() {
                            warn!("config_save: rejected, invalid TOML syntax (save not written)");
                        }
                        if let Ok(_parsed) = parse_result {
                            let write_result = fs::write(&state.config_path, &merged_config_str);
                            if let Err(e) = &write_result {
                                warn!("config_save: failed to write {}: {e}", state.config_path);
                            }
                            if write_result.is_ok() {
                                let success_msg = json!({
                                        "type": "config_status",
                                        "status": "success",
                                        "msg": "Config saved successfully. Restart Helix to apply changes."
                                    })
                                    .to_string();
                                let bus_msg = Message {
                                    to: "web_interface".to_string(),
                                    from: "config".to_string(),
                                    data: success_msg,
                                    timestamp: get_timestamp(),
                                };
                                let _ = state.bus.publish(bus_msg);

                                // Echo updated config back (redacted — never raw secrets)
                                let updated_config_msg = json!({
                                    "type": "config",
                                    "data": redacted_config_str(&merged_config_str)
                                })
                                .to_string();
                                let _ = state.msg_tx.send(updated_config_msg);
                            } else {
                                let error_msg = json!({
                                    "type": "config_status",
                                    "status": "error",
                                    "msg": "Failed to write config file."
                                })
                                .to_string();
                                let bus_msg = Message {
                                    to: "web_interface".to_string(),
                                    from: "config".to_string(),
                                    data: error_msg,
                                    timestamp: get_timestamp(),
                                };
                                let _ = state.bus.publish(bus_msg);
                            }
                        } else {
                            let error_msg = json!({
                                "type": "config_status",
                                "status": "error",
                                "msg": "Invalid TOML syntax."
                            })
                            .to_string();
                            let bus_msg = Message {
                                to: "web_interface".to_string(),
                                from: "config".to_string(),
                                data: error_msg,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);
                        }
                    }

                    // ── Manifest save ────────────────────────────────────
                    // Privileged write (the agent's system prompt): same auth
                    // gate as config_save.
                    "manifest_save" => {
                        if !state.auth_token.is_empty() && !authed {
                            warn!("manifest_save: unauthenticated save attempt rejected");
                            let error_msg = json!({
                                "type": "manifest_status",
                                "status": "error",
                                "msg": "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                            })
                            .to_string();
                            let bus_msg = Message {
                                to: "web_interface".to_string(),
                                from: "manifest".to_string(),
                                data: error_msg,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);
                            continue;
                        }
                        let new_manifest = json_val["data"].as_str().unwrap_or("");

                        // Task 265: log the failure server-side (the UI
                        // error reply alone leaves no journal trace).
                        let write_result = fs::write("system_manifest.md", new_manifest);
                        if let Err(e) = &write_result {
                            warn!("manifest_save: failed to write system_manifest.md: {e}");
                        }
                        if write_result.is_ok() {
                            let success_msg = json!({
                                "type": "manifest_status",
                                "status": "success",
                                "msg": "Manifest saved successfully."
                            })
                            .to_string();
                            let bus_msg = Message {
                                to: "web_interface".to_string(),
                                from: "manifest".to_string(),
                                data: success_msg,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);

                            // Echo updated manifest back
                            let updated_manifest_msg = json!({
                                "type": "manifest",
                                "data": new_manifest
                            })
                            .to_string();
                            let _ = state.msg_tx.send(updated_manifest_msg);
                        } else {
                            let error_msg = json!({
                                "type": "manifest_status",
                                "status": "error",
                                "msg": "Failed to write manifest file."
                            })
                            .to_string();
                            let bus_msg = Message {
                                to: "web_interface".to_string(),
                                from: "manifest".to_string(),
                                data: error_msg,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);
                        }
                    }

                    "slash_cmd" => {
                        // Task 313: mutating arm — same gate as config_save.
                        // The dispatcher behind handle_slash_command can send
                        // support email (/support approve + /support send),
                        // read customer drafts, and apply personas, so an
                        // unauthenticated client must never reach it. The
                        // rejection rides the arm's own ollama_response shape
                        // (via the bus, like a normal reply) so the UI shows
                        // it in chat; the command itself is not echoed —
                        // it never ran.
                        if !state.auth_token.is_empty() && !authed {
                            warn!("slash_cmd: unauthenticated attempt rejected");
                            let reply = serde_json::json!({
                                "type": "ollama_response",
                                "llm": "system",
                                "msg": "Not authenticated: send {\"type\":\"auth\",\"token\":\"...\"} first."
                            })
                            .to_string();
                            let bus_msg = crate::bus::Message {
                                to: "web_interface".to_string(),
                                from: "system".to_string(),
                                data: reply,
                                timestamp: get_timestamp(),
                            };
                            let _ = state.bus.publish(bus_msg);
                            continue;
                        }
                        let raw_cmd = json_val["cmd"].as_str().unwrap_or("").trim().to_string();
                        let cmd = normalize_slash_command(&raw_cmd).unwrap_or(raw_cmd);
                        let result = handle_slash_command(&cmd);
                        let msg_out = serde_json::json!({
                            "type": "user_msg",
                            "from": "You",
                            "data": cmd.clone()
                        })
                        .to_string();
                        let _ = state.msg_tx.send(msg_out);
                        let reply = serde_json::json!({
                            "type": "ollama_response",
                            "llm": "system",
                            "msg": result
                        })
                        .to_string();
                        let bus_msg = crate::bus::Message {
                            to: "web_interface".to_string(),
                            from: "system".to_string(),
                            data: reply,
                            timestamp: get_timestamp(),
                        };
                        let _ = state.bus.publish(bus_msg);
                    }

                    _ => {}
                }
            }
        }
    }

    recv_task.abort();
    cpu_forward_task.abort();
}

// ── Axum route helpers ────────────────────────────────────────────────────────

// ── WebSocket Origin check (review H1, task 369) ─────────────────────────────
// A malicious web page can open a WebSocket to this server from the victim's
// browser once the self-signed cert is accepted, so the /ws upgrade must
// only come from this server's own origin. Browsers always send `Origin` on
// a WS upgrade; non-browser clients (scripts, tests) send none, so an absent
// Origin is allowed — the threat is browser-driven. When Origin is present
// it must match the request `Host` (same host, same effective port,
// case-insensitive host); anything else — including `null` and malformed
// values — is rejected. This does NOT touch the `chat` arm's auth status:
// the ungated `chat` arm is a decided product choice.
fn ws_origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true; // Not a browser request.
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if origin == "null" {
        return false;
    }
    let Ok(uri) = origin.parse::<Uri>() else {
        return false;
    };
    let Some(o_auth) = uri.authority() else {
        return false;
    };
    // Effective port of the Origin: explicit, else the scheme default.
    let scheme_default = match uri.scheme_str() {
        Some("https") | Some("wss") => 443,
        _ => 80,
    };
    let o_port = o_auth.port_u16().unwrap_or(scheme_default);
    let Some(host) = headers.get(header::HOST) else {
        return false;
    };
    let Ok(host) = host.to_str() else {
        return false;
    };
    let Ok(h_auth) = host.parse::<Authority>() else {
        return false;
    };
    let h_port = h_auth.port_u16().unwrap_or(scheme_default);
    o_auth.host().eq_ignore_ascii_case(h_auth.host()) && o_port == h_port
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, &'static str)> {
    if !ws_origin_allowed(&headers) {
        warn!("rejected WS upgrade: Origin not allowed");
        return Err((StatusCode::FORBIDDEN, "websocket origin not allowed"));
    }
    Ok(ws.on_upgrade(move |socket| handle_ws(socket, state)))
}

async fn serve_index() -> Html<String> {
    Html(MAIN_HTML.to_string())
}

/// GET /mermaid.min.js — the vendored mermaid.js bundle (task 342),
/// served same-origin so the chat page has no external dependencies.
/// `application/javascript`; the bundle is baked in at compile time.
async fn serve_mermaid() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/javascript"),
    );
    (StatusCode::OK, headers, MERMAID_JS.as_bytes().to_vec())
}

// ── Log file handlers ────────────────────────────────────────────────────────

/// GET /artifacts/{name} — public read-only artifact download (task 336).
/// Same posture as the /logs/* reads: artifacts are outputs of ungated chat
/// turns. The name must be a bare filename (no `/`, `\`, NUL, or `"`); the
/// path is canonicalized under `artifacts/` and symlink escapes are rejected
/// with 400, missing files return 404. No POST/upload — writes happen only
/// server-side via the create_artifact tool, so no new mutation surface.
async fn serve_artifact(AxumPath(name): AxumPath<String>) -> impl IntoResponse {
    let bad = |msg: &'static str| {
        (
            StatusCode::BAD_REQUEST,
            HeaderMap::new(),
            msg.as_bytes().to_vec(),
        )
    };
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            HeaderMap::new(),
            b"artifact not found".to_vec(),
        )
    };

    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains('"')
    {
        return bad("invalid artifact name");
    }
    let base = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join("artifacts");
    let base_canon = match base.canonicalize() {
        Ok(p) => p,
        Err(_) => return not_found(),
    };
    let canon = match base_canon.join(&name).canonicalize() {
        Ok(p) => p,
        Err(_) => return not_found(),
    };
    if !canon.starts_with(&base_canon) {
        return bad("artifact path escapes the artifacts directory");
    }
    let bytes = match fs::read(&canon) {
        Ok(b) => b,
        Err(_) => return not_found(),
    };
    let ext = canon
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (content_type, attachment): (&str, bool) = match ext.as_str() {
        "html" => ("text/html; charset=utf-8", false),
        "svg" => ("image/svg+xml", false),
        "md" => ("text/markdown; charset=utf-8", false),
        "csv" => ("text/csv; charset=utf-8", false),
        "txt" => ("text/plain; charset=utf-8", false),
        "json" => ("application/json", false),
        "png" => ("image/png", false),
        _ => ("application/octet-stream", true),
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        content_type
            .parse()
            .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream")),
    );
    if attachment {
        headers.insert(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", name)
                .parse()
                .unwrap_or_else(|_| header::HeaderValue::from_static("attachment")),
        );
    }
    (StatusCode::OK, headers, bytes)
}

// ── Mini-browser 2FA affordance (tasks 350/355) ──────────────────────────

/// GET /browser/screenshot — one-shot screenshot of the headless Firefox
/// (task 355, minimal 2FA affordance: John sees the Google 2FA challenge
/// in the UI). Returns the PNG bytes. Token-gated via the protected
/// router. When the browser is disabled or unavailable the handler
/// answers 503 with a plain-text reason (the UI shows it) instead of
/// panicking or starting a browser on a GET.
async fn browser_screenshot() -> impl IntoResponse {
    if crate::io::browser::session_manager().is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            HeaderMap::new(),
            b"browser unavailable: [browser] is disabled or Firefox is not installed".to_vec(),
        );
    }
    match crate::io::browser::screenshot_png() {
        Ok(png) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("image/png"),
            );
            (StatusCode::OK, headers, png)
        }
        Err(msg) => (
            StatusCode::SERVICE_UNAVAILABLE,
            HeaderMap::new(),
            msg.into_bytes(),
        ),
    }
}

/// POST /browser/input — one-shot click/type/key into the headless
/// Firefox (task 355: type an authenticator code, or click "try another
/// way"). Body: {"kind": "click"|"type"|"key", "x": n, "y": n,
/// "text": "...", "key": "Enter"}. Token-gated via the protected router.
/// Validation errors (bad coords, unknown key, text too long) are 400;
/// a disabled/unavailable browser is 503.
#[derive(Deserialize)]
struct BrowserInputRequest {
    kind: String,
    // i64 (not u32): the session validates the 0..=10000 range, and a
    // negative JSON number must deserialize so it can be rejected there.
    x: Option<i64>,
    y: Option<i64>,
    text: Option<String>,
    key: Option<String>,
}

async fn browser_input(Json(req): Json<BrowserInputRequest>) -> impl IntoResponse {
    if crate::io::browser::session_manager().is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "browser unavailable"})),
        )
            .into_response();
    }
    match crate::io::browser::browser_input(&req.kind, req.x, req.y, req.text, req.key) {
        Ok(out) => (StatusCode::OK, Json(json!({"ok": true, "result": out}))).into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": msg})),
        )
            .into_response(),
    }
}

async fn serve_chat_log(State(state): State<AppState>) -> impl IntoResponse {
    let path = &state.logging.chat_log;
    if !std::path::Path::new(path).exists() {
        let _ = std::fs::write(path, "[INIT] Chat log created\n");
    }
    let content =
        fs::read_to_string(path).unwrap_or_else(|_| "chat_log.md not found or empty".to_string());
    Html(format!(
        "<pre style='white-space:pre-wrap;'>{}</pre>",
        html_escape(&content)
    ))
}

/// POST /logs/chat/clear — auth via require_web_token middleware (task 240).
async fn clear_chat_log(State(state): State<AppState>) -> impl IntoResponse {
    let init_line = format!(
        "[INIT] Chat log cleared via web UI at {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    );
    let _ = fs::write(&state.logging.chat_log, init_line);
    Html("<span style='color:#69f0ae'>Chat log cleared.</span>").into_response()
}

/// POST /logs/error/clear — auth via require_web_token middleware (task 240).
///
/// Task 276: the old handler cleared only `state.logging.error_log` (the
/// runtime file, 1 line on the R630) while the nightly review counts the
/// `log_to_file` stream (`~/.helix/logs/error_log.md`, 322k lines) — so
/// clearing from the UI changed nothing. Clear BOTH review candidates.
/// The INIT audit line written back is skipped by the review (task 276),
/// so it is never counted as an "error line" again.
async fn clear_error_log(State(state): State<AppState>) -> impl IntoResponse {
    let init_line = format!(
        "[INIT] Error log cleared via web UI at {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    );
    let home_log = error_log_path();
    let home_log_str = home_log.to_string_lossy().into_owned();
    let mut cleared: Vec<String> = Vec::new();
    for path in [&state.logging.error_log, &home_log_str] {
        if fs::write(path, &init_line).is_ok() {
            cleared.push(path.clone());
        }
    }
    Html(format!(
        "<span style='color:#69f0ae'>Error log cleared ({}).</span>",
        cleared.join(", ")
    ))
    .into_response()
}

/// GET /logs/error — the web UI error view.
///
/// M17: the view reads the CANONICAL error log — the HOME path
/// (`~/.helix/logs/error_log.md`) that `log_to_file` writes to. It used
/// to read `state.logging.error_log` (the runtime-relative
/// `logs/error_log.md`), which nothing writes to, so the view was blind
/// (1 line on the R630) while the real stream grew elsewhere.
/// `clear_error_log` still clears BOTH paths (the runtime file is a
/// legacy stale file); `check_error_logs` (the loop's own signal) also
/// reads both. The `LoggingConfig.error_log` field is retained as config
/// surface for the legacy runtime path.
async fn serve_error_log() -> impl IntoResponse {
    let path = error_log_path();
    if !path.exists() {
        let _ = std::fs::write(&path, "[INIT] Error log created\n");
    }
    let content =
        fs::read_to_string(&path).unwrap_or_else(|_| "error_log.md not found or empty".to_string());
    Html(format!(
        "<pre style='white-space:pre-wrap;'>{}</pre>",
        html_escape(&content)
    ))
}

async fn serve_bus_log(State(state): State<AppState>) -> impl IntoResponse {
    let content = fs::read_to_string(&state.logging.bus_log)
        .unwrap_or_else(|_| "bus_log.md not found or empty".to_string());
    Html(format!(
        "<pre style='white-space:pre-wrap;'>{}</pre>",
        html_escape(&content)
    ))
}

async fn serve_hartbeat_log(State(state): State<AppState>) -> impl IntoResponse {
    let content = fs::read_to_string(resolve_log_path(
        &state.config_path,
        &state.logging.hartbeat_log,
    ))
    .unwrap_or_else(|_| "hartbeat_log.md not found or empty".to_string());
    Html(format!(
        "<pre style='white-space:pre-wrap;'>{}</pre>",
        html_escape(&content)
    ))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Resolve a log path against the directory of the config file Helix actually
/// loaded (task 188). Relative paths in [logging] are interpreted there, not
/// in the process CWD — otherwise the web UI reads a different file than the
/// one the runtime writes.
fn resolve_log_path(config_path: &str, log_path: &str) -> String {
    let p = std::path::Path::new(log_path);
    if p.is_absolute() {
        return log_path.to_string();
    }
    let base = if config_path == "none" {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    } else {
        std::path::Path::new(config_path)
            .parent()
            .filter(|par| !par.as_os_str().is_empty())
            .map(|par| par.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    };
    base.join(p).to_string_lossy().to_string()
}

/// Read heartbeat.md (written by the tick loop in main.rs) and extract the
/// beat fields. Returns (tick, timestamp, uptime_secs, errors).
fn read_heartbeat_status(config_path: &str) -> Option<(u64, String, u64, u64)> {
    let content = std::fs::read_to_string(resolve_log_path(config_path, "heartbeat.md")).ok()?;
    crate::utils::parse_heartbeat_md(&content)
}

const MAIN_HTML: &str = include_str!("static/index.html");

/// Vendored mermaid.js 11.4.0 (task 342), committed under static/.
/// Served at /mermaid.min.js so the chat page renders diagrams with no
/// external (CDN) dependency. Verified in the sandbox with node --check
/// plus a stub-DOM load (global `mermaid` with `initialize`/`render`).
const MERMAID_JS: &str = include_str!("static/mermaid.min.js");

// ── Ops endpoint: web UI self-update via install.sh (tasks 228, 456) ────────
// Both mutate the host, so both are auth-gated with http_token_ok — the same
// gate as the log-clear endpoints. Fail-open only when no [web] auth_token.

/// Directory holding the ops job files (update script/log/pid), resolved with
/// the same config-dir rule as every other log path (task 188).
fn ops_dir(state: &AppState) -> std::path::PathBuf {
    let log = resolve_log_path(&state.config_path, "logs/web-update.log");
    std::path::Path::new(&log)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("logs"))
}

/// The checkout the running backend was built from: the directory holding the
/// config file Helix actually loaded (WorkingDirectory under systemd).
fn repo_dir(state: &AppState) -> std::path::PathBuf {
    std::path::Path::new(&state.config_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("/home/cobble/helix"))
        })
}

/// Single-quote a string for embedding in a shell script.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Is this pid alive? /proc-based, no extra crates.
fn process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

fn read_pid(path: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Last `n` chars of a file, char-boundary safe. Empty when unreadable.
fn tail_chars(path: &std::path::Path, n: usize) -> String {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    if content.len() <= n {
        return content;
    }
    let mut start = content.len() - n;
    while !content.is_char_boundary(start) {
        start += 1;
    }
    content[start..].to_string()
}

/// Request body for POST /ops/update: the operator's sudo password,
/// typed into the web UI password prompt. It is used exactly twice —
/// validated with `sudo -S -v`, then piped on stdin to the detached
/// update job — and is never logged, never written to disk, and never
/// passed in argv or the environment of any process this server spawns
/// directly. (Inside the update job it lives in a shell variable so
/// install.sh's own sudo calls can be fed; see build_update_script.)
#[derive(Deserialize)]
struct OpsUpdateRequest {
    // Option + default so a body without the field reaches the handler
    // and gets a structured 400 instead of axum's bare 422 rejection.
    #[serde(default)]
    password: Option<String>,
}

/// Shape-check a sudo password before it goes anywhere near sudo.
/// `sudo -S` reads one line, so a newline would smuggle a second line
/// into the job's stdin; NUL cannot cross exec boundaries at all.
fn sudo_password_shape_ok(password: &str) -> bool {
    !password.is_empty() && password.len() <= 1024 && !password.contains(['\n', '\r', '\0'])
}

/// Validate a sudo password by feeding it to `sudo -S -v` on stdin.
/// Stderr is discarded on purpose: the caller reports a plain
/// "password rejected" and sudo's own wording adds nothing but noise.
/// The program parameter exists so tests can substitute /bin/true and
/// /bin/false instead of a real sudo.
fn check_sudo_password_with(program: &str, password: &str) -> bool {
    use std::io::Write;
    let child = std::process::Command::new(program)
        .args(["-S", "-p", "", "-v"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A broken pipe here just means sudo exited early (NOPASSWD or a
        // still-valid timestamp); the exit status is the verdict.
        let _ = writeln!(stdin, "{password}");
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// Locate John's install.sh. It is deliberately NOT tracked in this
/// repo (task 435: it holds R630 paths and stays local) — on the R630
/// it lives at ~/install.sh and drives the checkout at ~/helix. A
/// checkout-local ./install.sh wins when present, so dropping one in
/// the repo dir later needs no code change.
fn find_install_script(
    repo: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let local = repo.join("install.sh");
    if local.is_file() {
        return Some(local);
    }
    let home_script = home?.join("install.sh");
    home_script.is_file().then_some(home_script)
}

/// Build the self-update shell script: run install.sh, nothing else.
///
/// install.sh already covers the whole drill — sudo upfront with a
/// keep-alive, live-config backup/restore around the build, git pull,
/// cargo build, the installer binary, and the final systemctl restart
/// of helix — which is why there is no separate Restart button or
/// endpoint anymore: one button, one script, restart included.
///
/// The sudo password arrives on this script's stdin (a pipe from the
/// web server; it is never in this file). The script reads one line
/// into a variable and defines a `sudo` shell function, exported so
/// install.sh (run with bash) inherits it: every sudo call install.sh
/// makes is fed the password via `sudo -S`, so the run never depends
/// on sudo's timestamp surviving the long build and never waits on a
/// terminal prompt nobody can answer. `sudo -n ...` calls (the
/// keep-alive tick) pass through untouched so their non-interactive
/// meaning is preserved. The variable is unset when install.sh exits.
///
/// Tradeoff, stated plainly: while the job runs, the password sits in
/// the job shell's environment (exported function + variable), readable
/// via /proc/<pid>/environ by the same user and root. That is the
/// price of feeding sudo inside a script we do not control; it is
/// still never on disk, never in the log, and gone when the job ends.
fn build_update_script(install_script: &str, log: &str, pid: &str) -> String {
    let install_q = sh_quote(install_script);
    let install_dir = std::path::Path::new(install_script)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| ".".to_string());
    let dir_q = sh_quote(&install_dir);
    let log_q = sh_quote(log);
    let pid_q = sh_quote(pid);
    format!(
        "echo $$ > {pid_q}\n{{\n\
         echo '=== helix web update (install.sh) started '$(date -u +%FT%TZ)' ==='\n\
         cd {dir_q} || {{ echo 'cannot cd to install.sh dir'; echo 'EXIT:1'; exit 1; }}\n\
         IFS= read -r HELIX_SUDO_PW || true\n\
         export HELIX_SUDO_PW\n\
         sudo() {{\n\
         case \" $* \" in\n\
         *\" -n \"*) command sudo \"$@\" ;;\n\
         *) printf '%s\\n' \"$HELIX_SUDO_PW\" | command sudo -S -p '' \"$@\" ;;\n\
         esac\n\
         }}\n\
         export -f sudo\n\
         export PATH=\"$HOME/.cargo/bin:$PATH\"\n\
         echo '--- ./install.sh ---'\n\
         bash {install_q}\n\
         rc=$?\n\
         unset HELIX_SUDO_PW\n\
         unset -f sudo\n\
         echo \"=== update finished rc=$rc '$(date -u +%FT%TZ)' ===\"\n\
         echo \"EXIT:$rc\"\n\
         }} >> {log_q} 2>&1\n"
    )
}

/// POST /ops/update — run install.sh detached, sudo password from the
/// web UI prompt (tasks 228, 456). Auth via require_web_token
/// middleware (task 240); TLS required because the body carries a
/// password. The old separate restart endpoint is gone: install.sh
/// restarts helix itself at the end of the run.
async fn ops_update(
    State(state): State<AppState>,
    body: Option<Json<OpsUpdateRequest>>,
) -> impl IntoResponse {
    use std::io::Write;
    let mut password = match body {
        Some(Json(req)) => req.password.unwrap_or_default(),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "sudo password required"})),
            )
                .into_response();
        }
    };
    // Every early return below must not leave the password sitting in
    // this stack frame longer than needed; clear it on the way out.
    macro_rules! fail {
        ($status:expr, $body:expr) => {{
            password.clear();
            password.shrink_to_fit();
            return ($status, Json($body)).into_response();
        }};
    }
    if !state.tls_enabled {
        fail!(
            StatusCode::FORBIDDEN,
            json!({
                "error": "update refused over plain HTTP",
                "hint": "the sudo password must not cross the network in clear; enable [web] tls_enabled or run ./install.sh by hand on the R630",
            })
        );
    }
    if !sudo_password_shape_ok(&password) {
        fail!(
            StatusCode::BAD_REQUEST,
            json!({"error": "sudo password required"})
        );
    }
    let dir = ops_dir(&state);
    let log_path = dir.join("web-update.log");
    let pid_path = dir.join("web-update.pid");
    if read_pid(&pid_path).is_some_and(process_alive) {
        let pid = read_pid(&pid_path).unwrap_or(0);
        fail!(
            StatusCode::CONFLICT,
            json!({"status": "already_running", "pid": pid})
        );
    }
    let repo = repo_dir(&state);
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let install_script = match find_install_script(&repo, home.as_deref()) {
        Some(p) => p,
        None => {
            fail!(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({
                    "error": "install.sh not found",
                    "hint": format!(
                        "looked for {} and ~/install.sh; the Update button runs that script and nothing else",
                        repo.join("install.sh").display()
                    ),
                })
            );
        }
    };
    // systemd-run --scope puts the job in its own cgroup, so the
    // systemctl restart at the end of install.sh can't SIGTERM the
    // updater mid-install and leave helix down. Without it we refuse
    // outright rather than run a job that kills itself halfway.
    let have_systemd_run = std::process::Command::new("systemd-run")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !have_systemd_run {
        fail!(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({
                "error": "systemd-run not available",
                "hint": "the updater must escape helix.service's cgroup before install.sh restarts it; run ./install.sh by hand on the R630",
            })
        );
    }
    // Validate before launching anything: a wrong password fails here,
    // in the UI, instead of halfway through a detached build. Sudo's
    // own failure delay / faillock is the rate limiter; the web token
    // gate in front of this endpoint is the first lock.
    if !check_sudo_password_with("sudo", &password) {
        fail!(
            StatusCode::UNAUTHORIZED,
            json!({"error": "sudo password rejected"})
        );
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        fail!(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": format!("cannot create ops dir: {e}")})
        );
    }
    let script = build_update_script(
        &install_script.to_string_lossy(),
        &log_path.to_string_lossy(),
        &pid_path.to_string_lossy(),
    );
    let script_path = dir.join("web-update.sh");
    if let Err(e) = std::fs::write(&script_path, &script) {
        fail!(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": format!("cannot write update script: {e}")})
        );
    }
    let _ = std::fs::write(
        &log_path,
        format!(
            "update requested at {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        ),
    );
    let _ = std::fs::remove_file(&pid_path);

    // setsid + spawn-without-wait: the endpoint never blocks on the job.
    // The password goes down the child's stdin pipe — the one and only
    // channel — and the pipe is closed right after.
    let unit = format!(
        "helix-web-update-{}",
        chrono::Local::now().format("%Y%m%d%H%M%S")
    );
    let spawned = std::process::Command::new("setsid")
        .args([
            "systemd-run",
            "--scope",
            &format!("--unit={unit}"),
            "--quiet",
            "bash",
        ])
        .arg(&script_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            fail!(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": format!("could not launch updater: {e}")})
            );
        }
    };
    let fed = child
        .stdin
        .take()
        .map(|mut stdin| writeln!(stdin, "{password}").is_ok())
        .unwrap_or(false);
    password.clear();
    password.shrink_to_fit();
    if !fed {
        let _ = child.kill();
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "could not hand the sudo password to the updater"})),
        )
            .into_response();
    }
    Json(json!({
        "status": "started",
        "via": "systemd-run --scope",
        "script": install_script.to_string_lossy(),
    }))
    .into_response()
}

/// GET /ops/update/status — poll the update job (task 228).
/// Auth via require_web_token middleware (task 240).
async fn ops_update_status(State(state): State<AppState>) -> impl IntoResponse {
    let dir = ops_dir(&state);
    let running = read_pid(&dir.join("web-update.pid")).is_some_and(process_alive);
    Json(json!({
        "running": running,
        "log_tail": tail_chars(&dir.join("web-update.log"), 6000),
    }))
    .into_response()
}

/// GET /ops/usage — per-day, per-backend token usage + spend (task 236).
/// Answers "where are usage stats": real metered tokens, not estimates.
/// Auth via require_web_token middleware (task 240).
async fn ops_usage() -> impl IntoResponse {
    Json(crate::router::spend::usage_summary_today()).into_response()
}

// ── SYSADMIN-01 support panel (task 259) ──────────────────────────────────

/// GET /support/status — poll-loop status snapshot (mode, last/next check,
/// quiet streak, unhandled count). Read-only.
async fn support_status() -> impl IntoResponse {
    Json(crate::support_watch::status_snapshot()).into_response()
}

/// GET /self_improve/status — self-improving loop snapshot (task 279):
/// phase, kill-switch states, budget counters, latest ledger entry.
/// Token-gated via the protected router (unlike /support/status, which
/// is public): loop phase and kill states are operator-only. Read-only;
/// no mutating endpoints exist in this phase.
async fn self_improve_status() -> impl IntoResponse {
    Json(crate::self_improve::status_snapshot()).into_response()
}

/// GET /api/agents/status — live running-agent view from actual state:
/// per-backend activity (in-flight map) + sub-agent registry rows, plus
/// running/finished counts so a caller need not recount. Ground truth
/// behind the UI badges; model-written rosters are not.
/// GET /api/mess-hall — listen-in window data. In-memory only;
/// nothing here was ever written to disk.
async fn mess_hall_list() -> impl IntoResponse {
    Json(serde_json::json!({"messages": crate::mess_hall::read(0)})).into_response()
}

async fn agents_status(State(state): State<AppState>) -> impl IntoResponse {
    Json(agents_status_value(&state)).into_response()
}

/// GET /api/agents/{role} — one defined agent detail: persona/config text,
/// current work, and that agent own registry history/orders. Token-gated.
async fn agent_detail(AxumPath(role): AxumPath<String>) -> impl IntoResponse {
    match agent_detail_value(&role) {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": e})),
        )
            .into_response(),
    }
}

fn agent_detail_value(role: &str) -> Result<Value, String> {
    let requested =
        crate::persona::sanitize_role(role).ok_or_else(|| "invalid role name".to_string())?;
    // Resolve display-name/title alias (corporal-vera,
    // intelligence-specialist) to the canonical persona stem
    // (chat-task-read, sentinel) so detail/history merge into one
    // agent.
    let canonical_requested = crate::persona::canonical_role_stem(&requested).to_string();
    let defined = crate::persona::list_defined_agents();
    let matched = defined.iter().find(|a| {
        let a_stem = crate::persona::sanitize_role(&a.role)
            .map(|s| crate::persona::canonical_role_stem(&s).to_string());
        a_stem.as_deref() == Some(canonical_requested.as_str())
            || crate::persona::sanitize_role(&a.name).as_deref() == Some(requested.as_str())
    });
    let stem = matched
        .and_then(|a| crate::persona::sanitize_role(&a.role))
        .map(|s| crate::persona::canonical_role_stem(&s).to_string())
        .unwrap_or_else(|| canonical_requested.clone());
    let persona = crate::persona::read_defined_agent_text(&stem);
    let has_persona = persona.is_ok();
    let (persona_text, path, pending_draft) = persona.unwrap_or_default();
    let name = matched
        .map(|a| a.name.clone())
        .filter(|n| {
            // Alias/old-default titles display canonical.
            crate::persona::sanitize_role(n)
                .is_none_or(|s| crate::persona::canonical_role_stem(&s) == s)
                && crate::persona::canonical_agent_name(&stem)
                    .is_none_or(|(old, _)| old != n.as_str())
        })
        .or_else(|| crate::persona::canonical_display_name(&stem).map(str::to_string))
        .unwrap_or_else(|| {
            stem.split(['-', '_'])
                .map(|w| {
                    let mut c = w.chars();
                    c.next()
                        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" ")
        });
    let name_stem = crate::persona::sanitize_role(&name);
    let history: Vec<Value> = crate::agents::subagent_registry::snapshot()
        .iter()
        .filter(|r| {
            // Canonicalize each record hint so alias runs and
            // canonical runs are one history.
            let hint = crate::persona::sanitize_role(&r.role_hint)
                .map(|s| crate::persona::canonical_role_stem(&s).to_string());
            hint.as_deref() == Some(stem.as_str())
                || hint == name_stem
                || crate::persona::sanitize_role(&r.role_hint) == name_stem
        })
        .map(crate::agents::subagent_registry::record_to_json)
        .collect();
    if !has_persona && history.is_empty() {
        return Err(format!("no defined agent or recorded runs for {}", stem));
    }
    let current: Vec<Value> = history
        .iter()
        .filter(|r| r["status"] == "working")
        .cloned()
        .collect();
    Ok(json!({
        "ok": true,
        "role": stem,
        "name": name,
        "status": if current.is_empty() { "idle" } else { "working" },
        "persona_path": format!("agents/{}.md", stem),
        "persona_file": path.display().to_string(),
        "persona_text": persona_text,
        "pending_draft": pending_draft,
        "has_persona": has_persona,
        "specialty": crate::persona::frontmatter_value(&persona_text, "specialty")
            .or_else(|| matched.map(|a| a.specialty.clone()).filter(|s| !s.is_empty()))
            .or_else(|| crate::persona::specialty_for_role(&stem).map(str::to_string))
            .unwrap_or_default(),
        "needs_upgrade": has_persona && crate::persona::persona_needs_upgrade(&persona_text),
        "current": current,
        "history": history,
    }))
}

#[derive(serde::Deserialize)]
struct AgentPersonaSave {
    persona_text: String,
}

/// POST /api/agents/{role} — save edited persona/config. Token-gated,
/// existing defined agents only, backups rotate in persona module.
async fn agent_persona_save(
    AxumPath(role): AxumPath<String>,
    Json(body): Json<AgentPersonaSave>,
) -> impl IntoResponse {
    match crate::persona::save_defined_agent_text(&role, &body.persona_text) {
        Ok(path) => Json(json!({"ok": true, "saved": path.display().to_string()})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        )
            .into_response(),
    }
}

/// POST /api/agents/{role}/upgrade — migrate an old-format persona to
/// the full template, preserving tools/orders. Token-gated; backups
/// rotate and a pending draft blocks it (persona module).
async fn agent_persona_upgrade(AxumPath(role): AxumPath<String>) -> impl IntoResponse {
    match crate::persona::upgrade_defined_agent(&role) {
        Ok(crate::persona::PersonaUpgrade::Upgraded(path)) => {
            Json(json!({"ok": true, "upgraded": true, "saved": path.display().to_string()}))
                .into_response()
        }
        Ok(crate::persona::PersonaUpgrade::AlreadyCurrent(path)) => {
            Json(json!({"ok": true, "upgraded": false, "saved": path.display().to_string()}))
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        )
            .into_response(),
    }
}

fn agents_status_value(state: &AppState) -> Value {
    let mut v: Value = serde_json::from_str(&agent_status_snapshot(state))
        .unwrap_or_else(|_| json!({"type": "agent_status", "backends": [], "subagents": []}));
    let subs = v["subagents"].as_array().cloned().unwrap_or_default();
    let running = subs.iter().filter(|s| s["status"] == "working").count();
    v["running"] = json!(running);
    v["finished"] = json!(subs.len() - running);
    let defined = v["defined_agents"].as_array().cloned().unwrap_or_default();
    v["defined"] = json!(defined.len());
    v["idle_defined"] = json!(defined.iter().filter(|a| a["status"] == "idle").count());
    v["generated_at_ms"] = json!(get_timestamp());
    v
}

/// GET /support/drafts — all drafts with full text (John must see the full
/// text before any approve/send tap). Read-only.
async fn support_drafts() -> impl IntoResponse {
    Json(crate::support_watch::drafts::list_drafts()).into_response()
}

/// Action body for the mutating /support endpoints.
#[derive(serde::Deserialize)]
struct SupportDraftAction {
    id: String,
}

fn support_action_result(
    r: Result<crate::support_watch::drafts::SupportDraft, String>,
) -> axum::response::Response {
    match r {
        Ok(d) => Json(serde_json::json!({"ok": true, "draft": d})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": e})),
        )
            .into_response(),
    }
}

/// POST /support/approve — auth via require_web_token middleware (task 240).
/// Approves a draft; does NOT send (two separate taps by design).
async fn support_approve(Json(a): Json<SupportDraftAction>) -> impl IntoResponse {
    support_action_result(crate::support_watch::drafts::approve_draft(&a.id))
}

/// POST /support/send — auth via require_web_token middleware (task 240).
/// Sends ONLY an approved draft (the hard invariant lives in drafts.rs).
async fn support_send(Json(a): Json<SupportDraftAction>) -> impl IntoResponse {
    support_action_result(crate::support_watch::drafts::send_draft(&a.id))
}

/// POST /support/discard — auth via require_web_token middleware (task 240).
async fn support_discard(Json(a): Json<SupportDraftAction>) -> impl IntoResponse {
    support_action_result(crate::support_watch::drafts::discard_draft(&a.id))
}

/// GET /api/voice/config — voice UI knobs (task 275).
/// Auth via require_web_token middleware (task 240).
/// Returns the non-sensitive `[voice]` UI settings the web page needs:
/// {"ok": true, "ptt_hotkey": "ControlRight", "autoplay": false}.
/// Empty ptt_hotkey means the push-to-talk hotkey is disabled.
async fn voice_config() -> impl IntoResponse {
    let cfg = crate::voice::live_config();
    Json(json!({
        "ok": true,
        "ptt_hotkey": cfg.ptt_hotkey,
        "autoplay": cfg.autoplay,
    }))
}

/// POST /api/voice/speak — TTS proxy (task 267.3).
/// Auth via require_web_token middleware (task 240).
/// Request: {"text": "...", "voice": "M1"?}. Response: audio/wav bytes.
/// Browser -> Helix -> voice box; the browser never touches the voice box
/// directly (no CORS wrestling, auth stays in Helix).
#[derive(Deserialize)]
struct VoiceSpeakRequest {
    text: String,
    voice: Option<String>,
    /// Reply sender/agent label (task 430): persona voice, then
    /// [voice.agents] map, then default_voice.
    agent: Option<String>,
}

async fn voice_speak(Json(req): Json<VoiceSpeakRequest>) -> impl IntoResponse {
    const MAX_TEXT_CHARS: usize = 20_000; // chunked at 2000 in voice client
    let bad = |msg: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": msg})),
        )
            .into_response()
    };
    let text = req.text.trim();
    if text.is_empty() {
        return bad("empty text");
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return bad("text too long (max 20000 chars)");
    }
    let cfg = crate::voice::live_config();
    let profile = crate::voice::resolve_voice(&cfg, req.agent.as_deref(), req.voice.as_deref());
    let voice_used = profile
        .voice
        .clone()
        .unwrap_or_else(|| cfg.default_voice.clone());
    match crate::voice::speak_with_profile(&cfg, text, &profile).await {
        Ok(wav) => (
            [
                (header::CONTENT_TYPE, "audio/wav".to_string()),
                (header::HeaderName::from_static("x-helix-voice"), voice_used),
            ],
            wav,
        )
            .into_response(),
        Err(e) => {
            // Metadata only: VoiceError::Display never contains audio/text.
            warn!("voice speak failed: {e}");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "error": e.to_string()})),
            )
                .into_response()
        }
    }
}

/// POST /api/voice/transcribe — STT proxy (task 268.3).
/// Auth via require_web_token middleware (task 240).
/// Multipart: file (audio bytes), language? -> {"ok": true, "text": "..."}.
async fn voice_transcribe(mut multipart: Multipart) -> impl IntoResponse {
    const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024; // 10 MB
    let bad = |status: StatusCode, msg: &str| {
        (status, Json(json!({"ok": false, "error": msg}))).into_response()
    };
    let mut audio: Option<(Vec<u8>, String)> = None; // (bytes, mime)
    let mut language: Option<String> = None;
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                warn!("voice transcribe: multipart parse failed: {e}");
                return bad(StatusCode::BAD_REQUEST, "bad multipart body");
            }
        };
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "file" | "audio" => {
                let mime = field
                    .content_type()
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let mut bytes = Vec::new();
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            if bytes.len() + chunk.len() > MAX_UPLOAD_BYTES {
                                return bad(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    "audio too large (max 10 MB)",
                                );
                            }
                            bytes.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            warn!("voice transcribe: upload read failed: {e}");
                            return bad(StatusCode::BAD_REQUEST, "failed reading upload");
                        }
                    }
                }
                audio = Some((bytes, mime));
            }
            "language" => {
                if let Ok(t) = field.text().await {
                    let t = t.trim().to_string();
                    if !t.is_empty() && t.len() <= 16 {
                        language = Some(t);
                    }
                }
            }
            _ => {}
        }
    }
    let (bytes, mime) = match audio {
        Some((b, m)) if !b.is_empty() => (b, m),
        _ => return bad(StatusCode::BAD_REQUEST, "missing audio file field"),
    };
    let filename = if mime.contains("webm") {
        "audio.webm"
    } else {
        "audio.wav"
    };
    let cfg = crate::voice::live_config();
    match crate::voice::transcribe(&cfg, &bytes, filename, &mime, language.as_deref()).await {
        Ok(text) => Json(json!({"ok": true, "text": text})).into_response(),
        Err(e) => {
            // Metadata only: never the transcript.
            warn!("voice transcribe failed: {e}");
            bad(StatusCode::BAD_GATEWAY, &e.to_string())
        }
    }
}

/// POST /api/upload — generic file upload (task 421).
/// Auth via require_web_token middleware (task 240).
/// Multipart: file (any bytes) -> {"ok": true, "filename": "...", "size": N,
/// "path": "uploads/..."}.
/// Saves in the Filing Cabinet under the Helix runtime dir
/// (support_watch::runtime_dir — the working dir in production, e.g.
/// /home/cobble/helix, so the file lands in uploads/ next to the config).
/// 10 MB limit, matching voice_transcribe. Filenames are sanitized to bare
/// names only (see sanitize_upload_filename) so a crafted multipart
/// filename cannot escape uploads/ or touch config paths. Re-uploading the
/// same name overwrites the previous file.
async fn file_upload(mut multipart: Multipart) -> impl IntoResponse {
    const MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024; // 10 MB
    let bad = |status: StatusCode, msg: &str| {
        (status, Json(json!({"ok": false, "error": msg}))).into_response()
    };
    let mut upload: Option<(Vec<u8>, String)> = None; // (bytes, filename)
    let mut drawer_field: Option<String> = None;
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                warn!("file upload: multipart parse failed: {e}");
                return bad(StatusCode::BAD_REQUEST, "bad multipart body");
            }
        };
        if field.name().unwrap_or("") == "drawer" {
            drawer_field = field.text().await.ok();
            continue;
        }
        if field.name().unwrap_or("") != "file" {
            continue;
        }
        let filename = match field.file_name().and_then(sanitize_upload_filename) {
            Some(f) => f,
            None => return bad(StatusCode::BAD_REQUEST, "invalid filename"),
        };
        let mut bytes = Vec::new();
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > MAX_UPLOAD_BYTES {
                        return bad(StatusCode::PAYLOAD_TOO_LARGE, "file too large (max 10 MB)");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => {
                    warn!("file upload: upload read failed: {e}");
                    return bad(StatusCode::BAD_REQUEST, "failed reading upload");
                }
            }
        }
        upload = Some((bytes, filename));
    }
    let (bytes, filename) = match upload {
        Some((b, f)) if !b.is_empty() => (b, f),
        Some((_, _)) => return bad(StatusCode::BAD_REQUEST, "empty file"),
        None => return bad(StatusCode::BAD_REQUEST, "missing file field"),
    };
    // Task 485: store in the Filing Cabinet, not loose uploads/.
    // Money documents (csv/xlsx/pdf statements, receipts) default to
    // Rosey's finance-2027 drawer; everything else to uploads. An
    // explicit drawer field must be on the allowlist.
    let drawer = match drawer_field.as_deref() {
        Some(d) if CABINET_DRAWERS.contains(&d) => d.to_string(),
        Some(_) => return bad(StatusCode::BAD_REQUEST, "invalid drawer"),
        None => default_cabinet_drawer(&filename).to_string(),
    };
    let entry = {
        let _g = cabinet_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut cab = match open_cabinet() {
            Ok(c) => c,
            Err(e) => {
                warn!("file upload: cabinet open failed: {e}");
                return bad(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "filing cabinet unavailable",
                );
            }
        };
        match cab.put(&drawer, &filename, &bytes) {
            Ok(e) => e,
            Err(crate::filing_cabinet::CabinetError::InvalidName(_)) => {
                return bad(StatusCode::BAD_REQUEST, "invalid filename");
            }
            Err(e) => {
                warn!("file upload: cabinet put failed: {e}");
                return bad(StatusCode::INTERNAL_SERVER_ERROR, "failed saving file");
            }
        }
    };
    Json(json!({
        "ok": true,
        "filename": entry.name,
        "size": entry.size,
        "drawer": entry.drawer,
        "sha256": entry.sha256,
        "path": format!("cabinet/{}/{}", entry.drawer, entry.name),
        "download_url": format!("/api/cabinet/download/{}/{}", entry.drawer, entry.name),
    }))
    .into_response()
}

/// Drawers the web UI may write to (task 485). Anything else is rejected
/// so a crafted multipart body cannot invent cabinet locations.
const CABINET_DRAWERS: &[&str] = &["uploads", "finance-2027", "documents", "township"];

/// Money documents go to Rosey's next-year finance drawer by default.
fn default_cabinet_drawer(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if [".csv", ".xlsx", ".xls", ".pdf", ".ofx", ".qfx"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        "finance-2027"
    } else {
        "uploads"
    }
}

/// Serializes cabinet manifest access across concurrent requests.
fn cabinet_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn open_cabinet() -> crate::filing_cabinet::CabinetResult<crate::filing_cabinet::FilingCabinet> {
    crate::filing_cabinet::FilingCabinet::open(crate::filing_cabinet::FilingCabinetConfig {
        enabled: true,
        root: crate::support_watch::runtime_dir().join("filing-cabinet"),
        ..Default::default()
    })
}

#[derive(Deserialize)]
struct CabinetListQuery {
    drawer: Option<String>,
}

/// GET /api/cabinet/list — token-gated cabinet index for the download
/// list. Metadata only (drawer/name/size/sha256/stored), no contents.
async fn cabinet_list(Query(q): Query<CabinetListQuery>) -> impl IntoResponse {
    if let Some(d) = q.drawer.as_deref()
        && !CABINET_DRAWERS.contains(&d)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "invalid drawer"})),
        )
            .into_response();
    }
    let _g = cabinet_lock().lock().unwrap_or_else(|e| e.into_inner());
    let cab = match open_cabinet() {
        Ok(c) => c,
        Err(e) => {
            warn!("cabinet list: open failed: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": "filing cabinet unavailable"})),
            )
                .into_response();
        }
    };
    let entries: Vec<Value> = cab
        .list(q.drawer.as_deref())
        .iter()
        .map(|e| {
            json!({
                "drawer": e.drawer, "name": e.name, "size": e.size,
                "sha256": e.sha256, "stored_unix": e.stored_unix,
                "download_url": format!("/api/cabinet/download/{}/{}", e.drawer, e.name),
            })
        })
        .collect();
    Json(json!({"ok": true, "entries": entries})).into_response()
}

/// GET /api/cabinet/download/{drawer}/{name} — token-gated download.
/// Drawer allowlist + cabinet manifest/hash verification fail closed:
/// traversal, unknown entries, and tampered files never serve bytes.
async fn cabinet_download(
    AxumPath((drawer, name)): AxumPath<(String, String)>,
) -> impl IntoResponse {
    let bad = |status: StatusCode, msg: &'static str| {
        (status, HeaderMap::new(), msg.as_bytes().to_vec()).into_response()
    };
    if !CABINET_DRAWERS.contains(&drawer.as_str())
        || sanitize_upload_filename(&name).is_none()
        || name.contains('"')
    {
        return bad(StatusCode::BAD_REQUEST, "invalid cabinet path");
    }
    let bytes = {
        let _g = cabinet_lock().lock().unwrap_or_else(|e| e.into_inner());
        let cab = match open_cabinet() {
            Ok(c) => c,
            Err(_) => {
                return bad(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "filing cabinet unavailable",
                );
            }
        };
        match cab.get(&drawer, &name) {
            Ok(b) => b,
            Err(crate::filing_cabinet::CabinetError::NotFound(_)) => {
                return bad(StatusCode::NOT_FOUND, "cabinet file not found");
            }
            Err(e) => {
                warn!("cabinet download refused: {e}");
                return bad(StatusCode::BAD_REQUEST, "cabinet file failed verification");
            }
        }
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(v) = format!("attachment; filename=\"{name}\"").parse() {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    (StatusCode::OK, headers, bytes).into_response()
}

/// Bare-filename check for uploads (task 421): the name must be a single
/// path component — no `/`, `\`, NUL, and not `.` or `..`. Anything else
/// is rejected so a crafted multipart filename cannot escape `uploads/`
/// (same shape as the serve_artifact name check).
fn sanitize_upload_filename(name: &str) -> Option<String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    Some(name.to_string())
}

/// Query for GET /api/display (task 422): which file, which page, and how
/// much rendered output the preview may carry.
#[derive(Deserialize)]
struct DisplayQuery {
    path: String,
    page: Option<u64>,
    max_bytes: Option<u64>,
}

/// GET /api/display — structured rendering of an uploaded/artifact file
/// (task 422). Token-gated via the protected router. Query: `path`
/// (`uploads/<name>`, `artifacts/<name>`, or a bare filename), `page`
/// (default 1), `max_bytes` (default 100_000, clamped to the 700 KB
/// in-context cap). Returns the same rendering the `display_file` model
/// tool produces, as JSON the web UI turns into a preview card. Confinement
/// and sensitive-name rules are the model tool's
/// (`display_file::display_file_json`); a bad path answers 400 with the
/// reason, never a stack trace or a filesystem path.
async fn display_file_handler(Query(q): Query<DisplayQuery>) -> impl IntoResponse {
    let page = q.page.unwrap_or(1) as usize;
    let max_bytes = q
        .max_bytes
        .unwrap_or(crate::tools::file_display::PREVIEW_CAP as u64) as usize;
    let v = crate::tools::file_display::display_file_json(&q.path, page, max_bytes);
    let status = if v["ok"].as_bool().unwrap_or(false) {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(v))
}

/// GET /api/uploads/{name} — raw bytes of an uploaded file (task 422).
/// Token-gated via the protected router: uploads/ may hold sensitive
/// files (bank statements), so unlike /artifacts/ this is NOT public.
/// The name must be a bare filename; the path is canonicalized under
/// uploads/ and symlink escapes are rejected with 400, missing files
/// return 404. The web UI fetches this with opsFetch (token header) and
/// renders images via a blob URL — an `<img>` tag cannot send the token
/// itself, so there is no public image URL to leak.
async fn serve_upload(AxumPath(name): AxumPath<String>) -> impl IntoResponse {
    let bad = |msg: &'static str| {
        (
            StatusCode::BAD_REQUEST,
            HeaderMap::new(),
            msg.as_bytes().to_vec(),
        )
    };
    let not_found = || {
        (
            StatusCode::NOT_FOUND,
            HeaderMap::new(),
            b"upload not found".to_vec(),
        )
    };
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains('"')
    {
        return bad("invalid upload name");
    }
    let base = crate::support_watch::runtime_dir().join("uploads");
    let base_canon = match base.canonicalize() {
        Ok(p) => p,
        Err(_) => return not_found(),
    };
    let canon = match base_canon.join(&name).canonicalize() {
        Ok(p) => p,
        Err(_) => return not_found(),
    };
    if !canon.starts_with(&base_canon) {
        return bad("upload path escapes the uploads directory");
    }
    let bytes = match fs::read(&canon) {
        Ok(b) => b,
        Err(_) => return not_found(),
    };
    let ext = canon
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let content_type: &str = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "csv" => "text/csv; charset=utf-8",
        "txt" | "md" => "text/plain; charset=utf-8",
        "json" => "application/json",
        _ => "application/octet-stream",
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        content_type
            .parse()
            .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream")),
    );
    (StatusCode::OK, headers, bytes)
}

/// Base URL advertised in the A2A agent card (M4, task 394).
/// When `[web] public_url` is set, it wins — the operator knows the URL
/// clients actually use. Otherwise the bind address is used, except a
/// loopback (127.0.0.1) or wildcard (0.0.0.0) bind advertises
/// `localhost` instead: 0.0.0.0 is not a connectable address, and the
/// self-signed cert covers localhost (plus 127.0.0.1 as an IP SAN).
fn agent_card_base_url(
    public_url: &str,
    scheme: &str,
    bind_ip: std::net::IpAddr,
    port: u16,
) -> String {
    let trimmed = public_url.trim().trim_end_matches('/');
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    let host = if bind_ip.is_loopback() || bind_ip.is_unspecified() {
        "localhost".to_string()
    } else {
        bind_ip.to_string()
    };
    format!("{}://{}:{}", scheme, host, port)
}

/// Returns true if a file exists AND contains valid PEM data (not a placeholder).
fn is_valid_pem(path: &str, expected_header: &str) -> bool {
    std::fs::read_to_string(path)
        .map(|s| s.contains(expected_header))
        .unwrap_or(false)
}

/// Generate self-signed certificate + key if they are missing or contain
/// placeholder content (not real PEM data).
/// M4 (task 394): the cert covers `localhost` AND the loopback IP
/// (127.0.0.1) AND the bind IP when it is a real address — the old
/// localhost-only cert did not cover the 127.0.0.1 / 0.0.0.0 the agent
/// card advertised, so TLS verification failed for IP-based clients.
/// The wildcard bind (0.0.0.0) is not a SAN — it is not an address a
/// client connects to. NOTE: regenerating only happens when the cert
/// is missing/invalid; an existing cert keeps its old SANs until it
/// is deleted and regenerated.
fn ensure_certificates(
    cert_path: &str,
    key_path: &str,
    bind_ip: std::net::IpAddr,
) -> Result<(), Box<dyn std::error::Error>> {
    let cert_ok = is_valid_pem(cert_path, "-----BEGIN CERTIFICATE-----");
    let key_ok = is_valid_pem(key_path, "-----BEGIN");

    if cert_ok && key_ok {
        return Ok(());
    }

    log::info!("TLS cert/key missing or invalid — generating self-signed certificate");

    let key_pair = rcgen::KeyPair::generate()?;
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()])?;
    let localhost_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1));
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress(localhost_ip));
    if bind_ip != localhost_ip && !bind_ip.is_unspecified() {
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(bind_ip));
    }
    let cert = params.self_signed(&key_pair)?;

    std::fs::write(cert_path, cert.pem())?;
    std::fs::write(key_path, key_pair.serialize_pem())?;

    log::info!(
        "Self-signed certificate written to {} / {}",
        cert_path,
        key_path
    );

    Ok(())
}

/// True when chat text is a known slash command (task 446). Unknown
/// slash text (paths, fractions) still goes to the model as chat.
#[cfg(test)]
fn is_known_slash_command(text: &str) -> bool {
    normalize_slash_command(text).is_some()
}

/// Normalize chat text to a known slash command, or None for ordinary
/// chat. Accepts an optional addressing prefix ("Helix: /emotion",
/// "Helix, /emotion") — John pasted the drill label verbatim on
/// 2026-12-19 and the model invented an emotion report because the
/// text did not start with '/'. Unknown slash text stays chat.
fn normalize_slash_command(text: &str) -> Option<String> {
    let mut rest = text.trim();
    if rest.len() > 5 && rest[..5].eq_ignore_ascii_case("helix") {
        let after = rest[5..].trim_start();
        if let Some(stripped) = after.strip_prefix(':').or_else(|| after.strip_prefix(',')) {
            rest = stripped.trim_start();
        }
    }
    let body = rest.strip_prefix('/')?;
    let verb = body.split_whitespace().next().unwrap_or("").to_lowercase();
    matches!(
        verb.as_str(),
        "status"
            | "tools"
            | "notes"
            | "note"
            | "beliefs"
            | "set"
            | "log"
            | "bayes"
            | "emotion"
            | "persona"
            | "support"
            | "updates"
            | "nest"
            | "ha"
            | "help"
    )
    .then(|| rest.to_string())
}

/// Execute a slash command typed directly in the chat box.
/// Returns the result string to display in the chat.
fn handle_slash_command(cmd: &str) -> String {
    let normalized = normalize_slash_command(cmd);
    let cmd = normalized.as_deref().unwrap_or(cmd);
    let parts: Vec<&str> = cmd.splitn(3, ' ').collect();
    let verb = parts[0].trim_start_matches('/').to_lowercase();
    let args = serde_json::json!({});

    match verb.as_str() {
        "status" => crate::tools::execute("system_status", &args),
        "tools" => crate::tools::execute("list_tools", &args),
        "notes" => crate::tools::execute("list_notes", &args),
        "beliefs" => crate::tools::execute("get_beliefs", &args),
        "note" => {
            // /note <title>
            let title = parts.get(1).copied().unwrap_or("untitled");
            crate::tools::execute("read_note", &serde_json::json!({"title": title}))
        }
        "set" => {
            // /set key=value
            let kv = parts.get(1).copied().unwrap_or("");
            if let Some((k, v)) = kv.split_once('=') {
                crate::tools::execute(
                    "set_belief",
                    &serde_json::json!({"key": k.trim(), "value": v.trim()}),
                )
            } else {
                "Usage: /set key=value".to_string()
            }
        }
        "log" => {
            // /log [filename] — default to chat_log.md
            let file = parts
                .get(1)
                .map(|f| {
                    if f.contains('/') {
                        f.to_string()
                    } else {
                        format!("logs/{}", f)
                    }
                })
                .unwrap_or_else(|| "logs/chat_log.md".to_string());
            crate::tools::execute("read_log", &serde_json::json!({"log_file": file}))
        }
        "bayes" => {
            // /bayes [show|status|update <evidence>|reset]
            let sub = parts.get(1).copied().unwrap_or("show").to_lowercase();
            match sub.as_str() {
                "show" | "status" => crate::tools::execute("bayes_show", &args),
                "reset" => crate::tools::execute("bayes_reset", &args),
                "update" => {
                    let evidence = parts.get(2).copied().unwrap_or("");
                    if evidence.is_empty() {
                        "Usage: /bayes update <evidence>\nExample: /bayes update positive_signal"
                            .to_string()
                    } else {
                        crate::tools::execute(
                            "bayes_update",
                            &serde_json::json!({"evidence": evidence}),
                        )
                    }
                }
                _ => format!(
                    "Unknown bayes sub-command '{}'.\nAvailable: /bayes show  /bayes status  /bayes update <evidence>  /bayes reset",
                    sub
                ),
            }
        }
        "emotion" => crate::emotion::debug_state(),
        "persona" => {
            // /persona [status|approve [role]|discard [role]|draft [role]]
            // Task 233: review self-authored persona drafts. Drafts land as
            // .pending and never go live without John's explicit approval.
            let sub = parts.get(1).copied().unwrap_or("status").to_lowercase();
            let role_arg = parts.get(2).copied().unwrap_or("").trim();
            // "agent" (or empty) means Helix's own agent.md; anything else is a role.
            let role_lower = role_arg.to_lowercase();
            let role: Option<&str> = match role_lower.as_str() {
                "" | "agent" | "helix" => None,
                r => Some(r),
            };
            let live_path = match crate::persona::persona_path(role) {
                Some(p) => p,
                None => return format!("Invalid role name '{}'.", role_arg),
            };
            match sub.as_str() {
                "status" => {
                    let mut lines = vec![format!(
                        "Persona self-authoring: {}",
                        if crate::persona::self_author_enabled() {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    )];
                    let live = if live_path.is_file() {
                        "present"
                    } else {
                        "missing"
                    };
                    lines.push(format!("{}: {}", live_path.display(), live));
                    let pending = crate::persona::list_pending();
                    if pending.is_empty() {
                        lines.push("No pending drafts.".to_string());
                    } else {
                        lines.push("Pending drafts (awaiting /persona approve):".to_string());
                        for p in pending {
                            lines.push(format!("  {}", p.display()));
                        }
                    }
                    lines.join("\n")
                }
                "approve" => match crate::persona::apply_pending_persona(&live_path) {
                    Ok(msg) => msg,
                    Err(e) => format!("Cannot approve: {}", e),
                },
                "discard" => match crate::persona::discard_pending_persona(&live_path) {
                    Ok(msg) => msg,
                    Err(e) => format!("Cannot discard: {}", e),
                },
                "draft" => {
                    if !crate::persona::self_author_enabled() {
                        "Persona self-authoring is disabled ([helix.persona] self_author)."
                            .to_string()
                    } else {
                        // Block this worker thread until the draft lands, same
                        // pattern as spawn_subagent's sync entry point.
                        let handle = match tokio::runtime::Handle::try_current() {
                            Ok(h) => h,
                            Err(_) => return "Drafting needs a Tokio runtime.".to_string(),
                        };
                        let role_owned = role.map(|r| r.to_string());
                        let out = tokio::task::block_in_place(|| {
                            handle.block_on(crate::persona::ensure_persona_file(
                                role_owned.as_deref(),
                            ))
                        });
                        match out {
                            Ok(p) => format!(
                                "Draft staged at {} — review with /persona status, then /persona approve{}.",
                                p.display(),
                                role.map(|r| format!(" {}", r)).unwrap_or_default()
                            ),
                            Err(e) => format!("Draft failed: {}", e),
                        }
                    }
                }
                _ => "Usage: /persona [status|approve [role]|discard [role]|draft [role]]"
                    .to_string(),
            }
        }
        "support" => {
            // /support [drafts|approve <id>|send <id>|discard <id>]
            // Task 257 (SYSADMIN-01): draft-for-review. Approve and send are
            // deliberately TWO steps — sending email is irreversible, and no
            // AUTOMATED path sends without John's explicit tap (see
            // drafts.rs for the exact scope — review S1).
            let sub = parts.get(1).copied().unwrap_or("drafts").to_lowercase();
            match sub.as_str() {
                "drafts" | "list" | "status" => {
                    let drafts = crate::support_watch::drafts::list_drafts();
                    if drafts.is_empty() {
                        "No support drafts. (Drafts appear here when the watcher flags new support@ mail.)".to_string()
                    } else {
                        let mut lines = vec![format!("Support drafts ({}):", drafts.len())];
                        for d in drafts {
                            lines.push(format!(
                                "\n[{}] {:?} — to: {} | subj: {}",
                                d.id, d.status, d.to, d.subject
                            ));
                            if !d.playbook_refs.is_empty() {
                                lines.push(format!("  playbook: {}", d.playbook_refs.join(", ")));
                            }
                            lines.push(format!("  in reply to: {}", d.in_reply_to));
                            lines.push(format!("  ── body ──\n{}", d.body));
                        }
                        lines.push(
                            "\nReview a draft above, then /support approve <id> and /support send <id> (two separate taps)."
                                .to_string(),
                        );
                        lines.join("\n")
                    }
                }
                "approve" => match parts.get(2) {
                    Some(id) => match crate::support_watch::drafts::approve_draft(id) {
                        Ok(d) => format!(
                            "Draft '{}' approved. It has NOT been sent — /support send {} to send it.",
                            d.id, d.id
                        ),
                        Err(e) => e,
                    },
                    None => "Usage: /support approve <id>".to_string(),
                },
                "send" => match parts.get(2) {
                    Some(id) => match crate::support_watch::drafts::send_draft(id) {
                        Ok(d) => format!("Draft '{}' sent to {}.", d.id, d.to),
                        Err(e) => e,
                    },
                    None => "Usage: /support send <id>  (only approved drafts send)".to_string(),
                },
                "discard" => match parts.get(2) {
                    Some(id) => match crate::support_watch::drafts::discard_draft(id) {
                        Ok(d) => format!("Draft '{}' discarded.", d.id),
                        Err(e) => e,
                    },
                    None => "Usage: /support discard <id>".to_string(),
                },
                _ => "Usage: /support [drafts|approve <id>|send <id>|discard <id>]".to_string(),
            }
        }
        "updates" => {
            // /updates [list|run <id>|discard <id>] — task 487. The model
            // tool only stages; this slash command is Johns approval gate
            // and the only execution path for update scripts.
            let sub = parts.get(1).copied().unwrap_or("list").to_lowercase();
            match sub.as_str() {
                "list" | "status" => crate::tools::server_updates::list_pending(),
                "run" => match parts.get(2) {
                    Some(id) => crate::tools::server_updates::run_pending(id),
                    None => "Usage: /updates run <id>  (see /updates list)".to_string(),
                },
                "discard" => match parts.get(2) {
                    Some(id) => crate::tools::server_updates::discard(id),
                    None => "Usage: /updates discard <id>".to_string(),
                },
                _ => "Usage: /updates [list|run <id>|discard <id>]".to_string(),
            }
        }
        "nest" | "ha" => {
            // /nest [status|discover|pending|approve <id>|discard <id>]
            // Task 487: approval is John-only here; the home_assistant
            // tool stages changes but cannot approve its own.
            let sub = parts.get(1).copied().unwrap_or("status").to_lowercase();
            match sub.as_str() {
                "status" => crate::tools::execute(
                    "home_assistant",
                    &serde_json::json!({"action": "status"}),
                ),
                "discover" => crate::tools::execute(
                    "home_assistant",
                    &serde_json::json!({"action": "discover"}),
                ),
                "pending" | "list" => crate::tools::home_assistant::pending_list(),
                "approve" => match parts.get(2) {
                    Some(id) => crate::tools::home_assistant::approve_pending(id),
                    None => "Usage: /ha approve <id>".to_string(),
                },
                "discard" => match parts.get(2) {
                    Some(id) => crate::tools::home_assistant::discard_pending(id),
                    None => "Usage: /ha discard <id>".to_string(),
                },
                _ => "Usage: /ha [status|discover|pending|approve <id>|discard <id>] (/nest alias)"
                    .to_string(),
            }
        }
        "help" => "Slash commands:\n\
             /status              — system health\n\
             /tools               — list all tools\n\
             /notes               — list saved notes\n\
             /note <title>        — read a note\n\
             /beliefs             — show agent beliefs\n\
             /set k=v             — store a belief\n\
             /log [file]          — tail a log file\n\
             /bayes show          — show Bayesian belief state\n\
             /bayes update <ev>   — apply Bayesian evidence update\n\
             /bayes reset         — reset to default priors\n\
             /emotion             — emotion bubble state (task 446)\n\
             /persona [status]    — persona files + pending drafts\n\
             /persona approve [r] — apply a pending persona draft\n\
             /persona discard [r] — discard a pending persona draft\n\
             /persona draft [r]   — draft a persona now (self-authoring)\n\
             /support drafts      — list pending support@ reply drafts\n\
             /support approve <id> — approve a draft (does NOT send)\n\
             /support send <id>   — send an approved draft\n\
             /support discard <id> — discard a draft\n\
             /ha status           — Nest mode and temperatures\n\
             /ha pending          — staged house changes awaiting approval\n\
             /ha approve <id>     — apply a staged house change (Nest/Roomba)\n\
             /ha discard <id>     — discard a staged house change\n\
             /help                — this message"
            .to_string(),
        other => format!("Unknown command '/{}'  — type /help for a list", other),
    }
}

#[cfg(test)]
mod tests {
    use super::auth::{http_token_ok, is_secret_key};
    use super::*;
    use crate::bus::Bus;
    use axum::http::HeaderMap;

    #[tokio::test]
    async fn test_server_start() {
        let bus = Arc::new(Bus::new());
        // Full start expects certs/port, but verifies no panic on startup path
        let routines = Arc::new(RwLock::new(
            crate::cron::registry::RoutineRegistry::load_or_seed(
                std::env::temp_dir().join("helix-test-routines.json"),
            ),
        ));
        tokio::spawn(async move {
            let _ = start_web_server(
                bus,
                8443,
                "".to_string(),
                "config.toml".to_string(),
                routines,
            )
            .await;
        });
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    // ── web auth (task 183) ─────────────────────────────────────────────────

    #[test]
    fn test_http_token_ok_no_token_configured() {
        // Empty token = open (startup warns); never lock the operator out.
        let headers = HeaderMap::new();
        assert!(http_token_ok("", &headers));
    }

    #[test]
    fn test_http_token_ok_rejects_missing_header() {
        let headers = HeaderMap::new();
        assert!(!http_token_ok("s3cret", &headers));
    }

    #[test]
    fn test_http_token_ok_accepts_bearer() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer s3cret".parse().unwrap());
        assert!(http_token_ok("s3cret", &headers));

        let mut wrong = HeaderMap::new();
        wrong.insert("authorization", "Bearer wrong".parse().unwrap());
        assert!(!http_token_ok("s3cret", &wrong));
    }

    #[test]
    fn test_http_token_ok_accepts_x_web_token() {
        let mut headers = HeaderMap::new();
        headers.insert("x-web-token", "s3cret".parse().unwrap());
        assert!(http_token_ok("s3cret", &headers));
        assert!(!http_token_ok("other", &headers));
    }

    #[test]
    fn test_constant_time_token_eq_matches_and_rejects() {
        // GIVEN identical tokens, WHEN compared, THEN they match.
        assert!(constant_time_token_eq("s3cret", "s3cret"));
        // WHEN they differ (or differ in length), THEN they never match.
        assert!(!constant_time_token_eq("s3cret", "wr0ng!"));
        assert!(!constant_time_token_eq("s3cret", "s3cret-longer"));
        assert!(!constant_time_token_eq("", "s3cret"));
    }

    #[test]
    fn test_is_secret_key_catches_hyphenated_and_bare_key() {
        // Hyphenated and bare forms must redact — the old list missed them.
        assert!(is_secret_key("api-key"));
        assert!(is_secret_key("credential"));
        assert!(is_secret_key("API_KEY"));
        // Non-secrets stay visible.
        assert!(!is_secret_key("username"));
        assert!(!is_secret_key("theme"));
    }

    #[test]
    fn test_web_config_defaults_bind_loopback() {
        // bind defaults to 127.0.0.1; auth_token defaults to empty.
        let cfg: WebConfig = toml::from_str("port = 8443").unwrap();
        assert_eq!(cfg.bind, "127.0.0.1");
        assert!(cfg.auth_token.is_empty());
    }

    #[test]
    fn test_web_config_parses_bind_and_token() {
        let cfg: WebConfig =
            toml::from_str("port = 8443\nbind = \"0.0.0.0\"\nauth_token = \"s3cret\"").unwrap();
        assert_eq!(cfg.bind, "0.0.0.0");
        assert_eq!(cfg.auth_token, "s3cret");
    }

    #[test]
    fn test_web_config_tls_defaults_on_when_omitted() {
        // M2 (task 392) fix: a [web] table that omits tls_enabled
        // (e.g. only sets auth_token) must default to TLS on, matching
        // WebConfig::default — not silently turn TLS off via bool's
        // serde default of false.
        let cfg: WebConfig = toml::from_str("auth_token = \"s3cret\"").unwrap();
        assert_eq!(cfg.auth_token, "s3cret");
        assert!(cfg.tls_enabled);
    }

    // ── M2 (task 392): config parse must not silently drop auth ──────────

    #[test]
    fn test_parse_config_salvages_web_when_other_section_is_bad() {
        // GIVEN a config whose [ollama] section is malformed (bad type)
        // but whose [web] section is good and carries an auth token:
        let cfg_str = "[helix]\nname = \"Helix\"\n\n\
                       [ollama]\nname = 123\n\n\
                       [web]\nport = 8443\ntls_enabled = false\nauth_token = \"s3cret\"\n";
        // WHEN parsed:
        let cfg = parse_config(cfg_str);
        // THEN the [web] settings survive — auth is NOT silently dropped:
        assert_eq!(cfg.web.auth_token, "s3cret");
        assert!(!cfg.web.tls_enabled);
    }

    #[test]
    fn test_parse_config_bad_web_falls_back_to_defaults() {
        // GIVEN a config whose [web] table itself is malformed:
        let cfg_str = "[helix]\nname = \"Helix\"\n\n\
                       [web]\nport = \"not-a-number\"\n";
        // WHEN parsed:
        let cfg = parse_config(cfg_str);
        // THEN we fall back to defaults (auth off, TLS on) without panicking:
        assert!(cfg.web.auth_token.is_empty());
        assert!(cfg.web.tls_enabled);
    }

    #[test]
    fn test_parse_config_valid_config_parses_whole() {
        // GIVEN a fully valid config:
        let cfg_str = "[helix]\nname = \"Helix\"\n\n\
                       [web]\nport = 8443\ntls_enabled = true\nauth_token = \"tok123\"\nbind = \"0.0.0.0\"\n";
        // WHEN parsed:
        let cfg = parse_config(cfg_str);
        // THEN everything is as configured:
        assert_eq!(cfg.web.auth_token, "tok123");
        assert!(cfg.web.tls_enabled);
        assert_eq!(cfg.web.bind, "0.0.0.0");
    }

    // ── M4 (task 394): agent card URL ─────────────────────────────────────

    #[test]
    fn test_agent_card_base_url_prefers_public_url() {
        // GIVEN a configured public URL, it wins over the bind address.
        let url = agent_card_base_url(
            "https://helix.example.com:8443/",
            "https",
            "0.0.0.0".parse().unwrap(),
            8443,
        );
        assert_eq!(url, "https://helix.example.com:8443");
    }

    #[test]
    fn test_agent_card_base_url_loopback_and_wildcard_use_localhost() {
        // GIVEN no public URL and a loopback or wildcard bind, the card
        // advertises localhost (cert-valid, and 0.0.0.0 is not connectable).
        let loopback = agent_card_base_url("", "https", "127.0.0.1".parse().unwrap(), 8443);
        assert_eq!(loopback, "https://localhost:8443");
        let wildcard = agent_card_base_url("", "http", "0.0.0.0".parse().unwrap(), 8080);
        assert_eq!(wildcard, "http://localhost:8080");
    }

    #[test]
    fn test_agent_card_base_url_specific_ip_is_used() {
        // GIVEN a specific LAN bind IP and no public URL, the IP is used.
        let url = agent_card_base_url("", "https", "192.168.1.168".parse().unwrap(), 8443);
        assert_eq!(url, "https://192.168.1.168:8443");
    }

    // ── config redaction (task 184) ─────────────────────────────────────────

    #[test]
    fn test_redacted_config_hides_secrets() {
        let cfg = "[helix]\nname = \"Helix\"\n\n\
                   [web]\nport = 8443\nauth_token = \"s3cret\"\n\
                   # a comment line\napi_key = \"key123\"\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("s3cret"), "token leaked: {}", red);
        assert!(!red.contains("key123"), "api key leaked: {}", red);
        assert!(red.contains(REDACTED));
        // Non-secrets and structure survive.
        assert!(red.contains("8443"));
        assert!(red.contains("[web]"));
        assert!(red.contains("# a comment line"));
        assert!(red.contains("name = \"Helix\""));
    }

    #[test]
    fn test_redacted_config_hides_hyphenated_keys() {
        // api-key (hyphenated) slipped through the old fragment list.
        let cfg = "[web]\nport = 8443\napi-key = \"key123\"\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("key123"), "hyphenated key leaked: {}", red);
        assert!(red.contains(REDACTED));
        assert!(red.contains("8443"));
    }

    #[test]
    fn test_redacted_config_section_aware() {
        // Same key name under different sections resolves per-section.
        let cfg = "[a]\npassword = \"pw-a\"\n[b]\npassword = \"pw-b\"\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("pw-a"));
        assert!(!red.contains("pw-b"));

        let new_text = "[a]\npassword = \"***REDACTED***\"\n[b]\npassword = \"pw-B2\"\n";
        let merged = restore_redacted_text(cfg, new_text);
        assert!(merged.contains("password = \"pw-a\""), "got: {}", merged);
        assert!(merged.contains("password = \"pw-B2\""), "got: {}", merged);
        assert!(!merged.contains(REDACTED));
    }

    #[test]
    fn test_restore_redacted_keeps_operator_changes() {
        let orig = "[web]\nauth_token = \"old-secret\"\nport = 8443\n";
        let new = "[web]\nauth_token = \"brand-new-secret\"\nport = 9999\n";
        let merged = restore_redacted_text(orig, new);
        assert!(
            merged.contains("auth_token = \"brand-new-secret\""),
            "got: {}",
            merged
        );
        assert!(merged.contains("port = 9999"), "got: {}", merged);
    }

    #[test]
    fn test_restore_redacted_no_placeholders_passthrough() {
        let orig = "a = 1\n";
        let new = "a = 2\n# comment\n";
        assert_eq!(restore_redacted_text(orig, new), new);
    }

    #[test]
    fn test_redacted_config_unparseable_shape_kept() {
        // Lines that don't look like key=value pass through untouched.
        let cfg = "just some text\n[unclosed\nkey_without_value\n";
        assert_eq!(redacted_config_str(cfg), cfg.trim_end());
    }

    // ── A2A routes (task 190) ────────────────────────────────────────────────

    /// Build the exact A2A router assembly used in `start_web_server`:
    /// public Agent Card + token-gated JSON-RPC endpoint.
    fn a2a_test_app() -> Router {
        let a2a_state = crate::a2a::A2aState::new("http://127.0.0.1:1".to_string(), 5);
        let token_state = Arc::new("s3cret".to_string());
        Router::new()
            .route("/.well-known/agent-card.json", get(crate::a2a::agent_card))
            .with_state(a2a_state.clone())
            .merge(
                Router::new()
                    .route("/a2a", post(crate::a2a::a2a_jsonrpc))
                    .route_layer(middleware::from_fn_with_state(
                        token_state,
                        require_web_token,
                    ))
                    .with_state(a2a_state),
            )
    }

    #[tokio::test]
    async fn test_a2a_agent_card_is_public() {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .uri("/.well-known/agent-card.json")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = a2a_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let card: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(card["protocolVersion"], "1.0");
        assert_eq!(card["authentication"]["schemes"][0], "bearer");
    }

    #[tokio::test]
    async fn test_a2a_jsonrpc_requires_token() {
        use tower::ServiceExt;
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tasks/list","params":{}}"#;
        // No token -> 401.
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/a2a")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let resp = a2a_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // Wrong token -> 401.
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/a2a")
            .header("content-type", "application/json")
            .header("authorization", "Bearer wrong-token")
            .body(axum::body::Body::from(body))
            .unwrap();
        let resp = a2a_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_a2a_jsonrpc_dispatch_with_token() {
        use tower::ServiceExt;
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/a2a")
            .header("content-type", "application/json")
            .header("authorization", "Bearer s3cret")
            .body(axum::body::Body::from(
                r#"{"jsonrpc":"2.0","id":7,"method":"tasks/list","params":{}}"#,
            ))
            .unwrap();
        let resp = a2a_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], 7);
        assert!(v["result"].is_array());
    }

    // ── support endpoints (task 259, SYSADMIN-01) ───────────────────────────

    /// Build the support route assembly used in `start_web_server`:
    /// read-only GETs public, mutating POSTs behind require_web_token.
    /// Test bearer token, assembled (not a literal) so secret-redaction
    /// never rewrites it out from under the test.
    fn support_test_token() -> String {
        ["helix", "support", "test", "token"].join("-")
    }

    fn support_test_app() -> Router {
        let token_state = Arc::new(support_test_token());
        Router::new()
            .route("/support/status", get(support_status))
            .route("/support/drafts", get(support_drafts))
            .merge(
                Router::new()
                    .route("/support/approve", post(support_approve))
                    .route("/support/send", post(support_send))
                    .route("/support/discard", post(support_discard))
                    .route_layer(middleware::from_fn_with_state(
                        token_state.clone(),
                        require_web_token,
                    ))
                    .with_state(()),
            )
    }

    fn support_route_env(name: &str) -> crate::tools::subagent_tool::TestEnvGuard {
        // Hermetic: disabled MCP (the bridge panics on the current-thread
        // test runtime when [mcp] is ambient-enabled), isolated runtime dir.
        let guard = crate::tools::subagent_tool::test_env_lock();
        crate::mcp_client::clear_test_overrides();
        crate::mcp_client::override_config_for_tests(crate::config::mcp::McpConfig::default());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::support_watch::override_runtime_dir_for_tests(dir);
        guard
    }

    fn support_stage_draft() -> crate::support_watch::drafts::SupportDraft {
        let msg = crate::support_watch::IncomingMail {
            id: "m-route-1".into(),
            from: "customer@example.com".into(),
            subject: "help".into(),
            snippet: "x".into(),
        };
        crate::support_watch::drafts::stage_draft(&msg, "Route test body.", vec![]).unwrap()
    }

    #[tokio::test]
    async fn support_status_and_drafts_are_public() {
        use tower::ServiceExt;
        let _g = support_route_env("helix-support-route-public");
        for uri in ["/support/status", "/support/drafts"] {
            let req = axum::http::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = support_test_app().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "GET {uri} must be public");
        }
        // Status shape carries the poll-loop fields (task 259.3).
        let req = axum::http::Request::builder()
            .uri("/support/status")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = support_test_app().oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        for key in [
            "mode",
            "last_check_ms",
            "next_check_ms",
            "quiet_streak",
            "unhandled_count",
        ] {
            assert!(v.get(key).is_some(), "status missing '{key}'");
        }
    }

    /// Test bearer <redacted>, assembled (not a literal) so secret-redaction
    /// never rewrites it out from under the test.
    fn self_improve_test_token() -> String {
        ["helix", "self", "improve", "test", "token"].join("-")
    }

    fn self_improve_test_app() -> Router {
        let token_state = Arc::new(self_improve_test_token());
        Router::new()
            .route("/self_improve/status", get(self_improve_status))
            .route_layer(middleware::from_fn_with_state(
                token_state.clone(),
                require_web_token,
            ))
            .with_state(())
    }

    #[tokio::test]
    async fn self_improve_status_requires_token_and_reports_snapshot() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        // Hermetic runtime dir for the loop: config + routines + ledger.
        let dir = std::env::temp_dir().join("helix-self-improve-route");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::self_improve::override_runtime_dir_for_tests(dir.clone());
        std::fs::write(
            dir.join("config.toml"),
            "[self_improve]\nenabled = true\nphase = 0\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("routines.json"),
            r#"[{"id":"self-improve","enabled":true}]"#,
        )
        .unwrap();
        // One ledger cycle so latest_ledger is non-null.
        let inputs = crate::self_improve::metrics::CycleInputs {
            support_stats: serde_json::json!({"mode": "normal_night"}),
            ..Default::default()
        };
        let cfg = crate::self_improve::SelfImproveConfig {
            enabled: true,
            ..Default::default()
        };
        crate::self_improve::metrics::collect_cycle(&dir, &cfg, inputs, 1_000).unwrap();

        let get = |auth: Option<String>| {
            let mut b = axum::http::Request::builder().uri("/self_improve/status");
            if let Some(a) = auth {
                b = b.header("authorization", a);
            }
            b.body(axum::body::Body::empty()).unwrap()
        };
        // No token -> 401.
        let resp = self_improve_test_app().oneshot(get(None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "no token");
        // Wrong token -> 401.
        let resp = self_improve_test_app()
            .oneshot(get(Some(format!(
                "Bearer {}-wrong",
                self_improve_test_token()
            ))))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "wrong token");
        // Right token -> 200 + full snapshot shape (task 279.2).
        let resp = self_improve_test_app()
            .oneshot(get(Some(format!("Bearer {}", self_improve_test_token()))))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "right token");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["phase"], 0);
        assert_eq!(v["enabled"], true);
        assert_eq!(v["kill_switches"]["config_enabled"], true);
        assert_eq!(v["kill_switches"]["stop_file_present"], false);
        assert_eq!(v["kill_switches"]["routine_enabled"], true);
        assert_eq!(v["budgets"]["max_proposals_per_week"], 3);
        assert_eq!(v["budgets"]["max_open_per_signature"], 1);
        assert_eq!(v["budgets"]["max_cycle_minutes"], 60);
        assert_eq!(v["budgets"]["max_diff_lines"], 500);
        assert_eq!(v["budgets"]["proposals_open"], 0);
        assert_eq!(v["latest_ledger"]["timestamp_ms"], 1_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn support_mutations_require_token() {
        use tower::ServiceExt;
        let _g = support_route_env("helix-support-route-auth");
        let d = support_stage_draft();
        let body = format!(r#"{{"id":"{}"}}"#, d.id);
        for uri in ["/support/approve", "/support/send", "/support/discard"] {
            // No token -> 401.
            let req = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.clone()))
                .unwrap();
            let resp = support_test_app().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "POST {uri} without token"
            );
            // Wrong token -> 401.
            let req = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header(
                    "authorization",
                    format!("Bearer {}-wrong", support_test_token()),
                )
                .body(axum::body::Body::from(body.clone()))
                .unwrap();
            let resp = support_test_app().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "POST {uri} with wrong token"
            );
        }
    }

    #[tokio::test]
    async fn support_approve_send_flow_via_routes() {
        use tower::ServiceExt;
        let _g = support_route_env("helix-support-route-flow");
        let d = support_stage_draft();
        let body = format!(r#"{{"id":"{}"}}"#, d.id);
        let post = |uri: &str, body: String| {
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", support_test_token()))
                .body(axum::body::Body::from(body))
                .unwrap()
        };
        // Approve with token -> ok.
        let resp = support_test_app()
            .oneshot(post("/support/approve", body.clone()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // Send without approve would 400 — but this one IS approved; stub the
        // send tool so no real binary is needed.
        crate::mcp_client::override_tool_definitions_for_tests(vec![serde_json::json!(
            {"type":"function","function":{"name":"mcp__mail__send_message","description":"send","parameters":{}}}
        )]);
        crate::mcp_client::stub_try_execute_for_tests("mcp__mail__send_message", "queued");
        let resp = support_test_app()
            .oneshot(post("/support/send", body.clone()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["draft"]["status"], "sent");
    }

    #[tokio::test]
    async fn support_send_unapproved_is_bad_request() {
        use tower::ServiceExt;
        let _g = support_route_env("helix-support-route-noauto");
        let d = support_stage_draft();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/support/send")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", support_test_token()))
            .body(axum::body::Body::from(format!(r#"{{"id":"{}"}}"#, d.id)))
            .unwrap();
        let resp = support_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("not approved"));
    }

    // ── voice endpoints (tasks 267.3, 268.3) ───────────────────────────────

    /// Build the voice route assembly mirroring `start_web_server`:
    /// both POSTs behind require_web_token.
    fn voice_test_app() -> Router {
        let token_state = Arc::new(support_test_token());
        Router::new()
            .route("/api/voice/speak", post(voice_speak))
            .route("/api/voice/transcribe", post(voice_transcribe))
            .route_layer(middleware::from_fn_with_state(
                token_state.clone(),
                require_web_token,
            ))
            .with_state(())
    }

    fn voice_post(
        uri: &str,
        body: axum::body::Body,
        content_type: &str,
        token: Option<&str>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut b = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", content_type);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        b.body(body).unwrap()
    }

    #[tokio::test]
    async fn voice_speak_requires_token() {
        use tower::ServiceExt;
        let req = voice_post(
            "/api/voice/speak",
            axum::body::Body::from(r#"{"text":"hi"}"#),
            "application/json",
            None,
        );
        let resp = voice_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn voice_speak_rejects_empty_text() {
        use tower::ServiceExt;
        let tok = support_test_token();
        let req = voice_post(
            "/api/voice/speak",
            axum::body::Body::from(r#"{"text":"   "}"#),
            "application/json",
            Some(tok.as_str()),
        );
        let resp = voice_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], "empty text");
    }

    #[tokio::test]
    async fn voice_speak_rejects_too_long_text() {
        use tower::ServiceExt;
        let tok = support_test_token();
        let long = "x".repeat(20_001);
        let req = voice_post(
            "/api/voice/speak",
            axum::body::Body::from(format!(r#"{{"text":"{long}"}}"#)),
            "application/json",
            Some(tok.as_str()),
        );
        let resp = voice_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn voice_transcribe_requires_token() {
        use tower::ServiceExt;
        let req = voice_post(
            "/api/voice/transcribe",
            axum::body::Body::from("x"),
            "multipart/form-data; boundary=y",
            None,
        );
        let resp = voice_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn voice_transcribe_requires_audio_file() {
        use tower::ServiceExt;
        let tok = support_test_token();
        // Multipart with only a language field: no audio -> 400, and the
        // voice box is never contacted (validation happens first).
        let boundary = "testboundary123";
        let body = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nen\r\n--{b}--\r\n",
            b = boundary
        );
        let req = voice_post(
            "/api/voice/transcribe",
            axum::body::Body::from(body),
            &format!("multipart/form-data; boundary={boundary}"),
            Some(tok.as_str()),
        );
        let resp = voice_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["error"], "missing audio file field");
    }

    // ── file upload (task 421) ─────────────────────────────────────────────
    fn file_upload_test_app() -> Router {
        let token_state = Arc::new(support_test_token());
        Router::new()
            .route("/api/upload", post(file_upload))
            .route("/api/cabinet/list", get(cabinet_list))
            .route(
                "/api/cabinet/download/{drawer}/{name}",
                get(cabinet_download),
            )
            // Mirror the production route (10 MiB + 64 KiB framing slack):
            // without this, axum's default 2 MB body limit rejects a
            // 10 MB upload in the extractor (400) before the handler's
            // own 10 MB check can fire (413).
            .layer(DefaultBodyLimit::max(10 * 1024 * 1024 + 64 * 1024))
            .route_layer(middleware::from_fn_with_state(
                token_state.clone(),
                require_web_token,
            ))
            .with_state(())
    }

    /// Hermetic uploads dir: the runtime-dir override is process-global,
    /// so tests that use it must hold test_env_lock().
    fn file_upload_test_env(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::support_watch::override_runtime_dir_for_tests(dir.clone());
        dir
    }

    fn upload_multipart_body(boundary: &str, filename: &str, content: &[u8]) -> Vec<u8> {
        let mut body = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{f}\"\r\nContent-Type: text/csv\r\n\r\n",
            b = boundary,
            f = filename
        )
        .into_bytes();
        body.extend_from_slice(content);
        body.extend_from_slice(format!("\r\n--{b}--\r\n", b = boundary).as_bytes());
        body
    }

    #[tokio::test]
    async fn file_upload_requires_token() {
        use tower::ServiceExt;
        let req = voice_post(
            "/api/upload",
            axum::body::Body::from("x"),
            "multipart/form-data; boundary=y",
            None,
        );
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn file_upload_saves_file_in_cabinet() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = file_upload_test_env("helix-file-upload-saves");
        let tok = support_test_token();
        let boundary = "uploadboundary1";
        let content = b"date,vendor,amount\n2026-11-29,Test,1.00\n";
        let req = voice_post(
            "/api/upload",
            axum::body::Body::from(upload_multipart_body(boundary, "statement.csv", content)),
            &format!("multipart/form-data; boundary={boundary}"),
            Some(tok.as_str()),
        );
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["filename"], "statement.csv");
        assert_eq!(v["size"], content.len());
        // Task 485: money docs file into Rosey finance-2027 drawer.
        assert_eq!(v["drawer"], "finance-2027");
        assert_eq!(v["path"], "cabinet/finance-2027/statement.csv");
        let saved = std::fs::read(
            dir.join("filing-cabinet")
                .join("finance-2027")
                .join("statement.csv"),
        )
        .unwrap();
        assert_eq!(saved, content);
        // List + download roundtrip, token-gated.
        let req = display_get("/api/cabinet/list", None);
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let req = display_get("/api/cabinet/list", Some(tok.as_str()));
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["entries"][0]["drawer"], "finance-2027");
        assert_eq!(v["entries"][0]["name"], "statement.csv");
        let req = display_get(
            "/api/cabinet/download/finance-2027/statement.csv",
            Some(tok.as_str()),
        );
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()
                .get("content-disposition")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("attachment")
        );
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(b.as_ref(), content.as_slice());
        // Bad drawer and missing entry fail closed.
        for (uri, want) in [
            ("/api/cabinet/download/etc/passwd", StatusCode::BAD_REQUEST),
            (
                "/api/cabinet/download/finance-2027/nope.csv",
                StatusCode::NOT_FOUND,
            ),
            ("/api/cabinet/list?drawer=etc", StatusCode::BAD_REQUEST),
        ] {
            let req = display_get(uri, Some(tok.as_str()));
            let resp = file_upload_test_app().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), want, "uri {uri}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── file display (task 422) ────────────────────────────────────────────
    fn display_test_app() -> Router {
        let token_state = Arc::new(support_test_token());
        Router::new()
            .route("/api/display", get(display_file_handler))
            .route("/api/uploads/{name}", get(serve_upload))
            .route_layer(middleware::from_fn_with_state(
                token_state.clone(),
                require_web_token,
            ))
            .with_state(())
    }

    fn display_get(uri: &str, token: Option<&str>) -> axum::http::Request<axum::body::Body> {
        let mut b = axum::http::Request::builder().method("GET").uri(uri);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        b.body(axum::body::Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn display_requires_token() {
        use tower::ServiceExt;
        let req = display_get("/api/display?path=statement.csv", None);
        let resp = display_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let req = display_get("/api/uploads/statement.csv", None);
        let resp = display_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn display_csv_renders_table() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = file_upload_test_env("helix-file-display-csv");
        let tok = support_test_token();
        let content = b"date,vendor,amount\n2026-11-29,Acme,12.50\n";
        std::fs::create_dir_all(dir.join("uploads")).unwrap();
        std::fs::write(dir.join("uploads").join("statement.csv"), content).unwrap();
        let req = display_get(
            "/api/display?path=uploads/statement.csv",
            Some(tok.as_str()),
        );
        let resp = display_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["kind"], "csv");
        assert!(
            v["content"]
                .as_str()
                .unwrap()
                .contains("| date | vendor | amount |")
        );
        assert!(
            v["content"]
                .as_str()
                .unwrap()
                .contains("| 2026-11-29 | Acme | 12.50 |")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn display_rejects_traversal_and_sensitive_names() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = file_upload_test_env("helix-file-display-traversal");
        let tok = support_test_token();
        for path in [
            "uploads/../config.toml",
            "uploads/config.toml",
            "uploads/.env",
        ] {
            let req = display_get(&format!("/api/display?path={}", path), Some(tok.as_str()));
            let resp = display_test_app().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "path {path}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn serve_upload_returns_bytes_with_content_type() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = file_upload_test_env("helix-file-display-serve");
        let tok = support_test_token();
        // Minimal 1x1 PNG (signature + IHDR + IEND).
        let png: Vec<u8> = {
            let mut v: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
            v.extend_from_slice(&[0, 0, 0, 13]);
            v.extend_from_slice(b"IHDR");
            v.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
            v.extend_from_slice(&[0, 0, 0, 0]);
            v.extend_from_slice(b"IEND");
            v.extend_from_slice(&[0, 0, 0, 0]);
            v
        };
        std::fs::create_dir_all(dir.join("uploads")).unwrap();
        std::fs::write(dir.join("uploads").join("pic.png"), &png).unwrap();
        let req = display_get("/api/uploads/pic.png", Some(tok.as_str()));
        let resp = display_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("content-type").unwrap(), "image/png");
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(b.as_ref(), png.as_slice());
        let req = display_get("/api/uploads/nope.png", Some(tok.as_str()));
        let resp = display_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn file_upload_rejects_path_traversal() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = file_upload_test_env("helix-file-upload-traversal");
        let tok = support_test_token();
        let boundary = "uploadboundary2";
        let req = voice_post(
            "/api/upload",
            axum::body::Body::from(upload_multipart_body(boundary, "../../evil.txt", b"pwned")),
            &format!("multipart/form-data; boundary={boundary}"),
            Some(tok.as_str()),
        );
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["error"], "invalid filename");
        // Nothing escaped the uploads dir (or was written at all).
        assert!(!dir.join("evil.txt").exists());
        assert!(
            !dir.join("filing-cabinet")
                .join("uploads")
                .join("evil.txt")
                .exists()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn file_upload_rejects_oversize() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = file_upload_test_env("helix-file-upload-oversize");
        let tok = support_test_token();
        let boundary = "uploadboundary3";
        // One byte over the 10 MB handler limit.
        let content = vec![b'x'; 10 * 1024 * 1024 + 1];
        let req = voice_post(
            "/api/upload",
            axum::body::Body::from(upload_multipart_body(boundary, "big.csv", &content)),
            &format!("multipart/form-data; boundary={boundary}"),
            Some(tok.as_str()),
        );
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["error"], "file too large (max 10 MB)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn file_upload_requires_file_field() {
        use tower::ServiceExt;
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = file_upload_test_env("helix-file-upload-nofile");
        let tok = support_test_token();
        let boundary = "uploadboundary4";
        let body = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhello\r\n--{b}--\r\n",
            b = boundary
        );
        let req = voice_post(
            "/api/upload",
            axum::body::Body::from(body),
            &format!("multipart/form-data; boundary={boundary}"),
            Some(tok.as_str()),
        );
        let resp = file_upload_test_app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["error"], "missing file field");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_upload_filename_rejects_bad_names() {
        for bad in ["", ".", "..", "a/b.txt", "a\\b.txt", "/abs.txt", "a\0b"] {
            assert_eq!(sanitize_upload_filename(bad), None, "must reject {bad:?}");
        }
        assert_eq!(
            sanitize_upload_filename("statement.csv"),
            Some("statement.csv".to_string())
        );
        assert_eq!(
            sanitize_upload_filename("my file (1).csv"),
            Some("my file (1).csv".to_string())
        );
    }

    // ── ops endpoint: install.sh update with sudo password (228, 456) ───────
    // No restart endpoint: install.sh restarts helix itself, so the old
    // Restart button/endpoint (task 229) were merged into Update.
    #[test]
    fn build_update_script_runs_install_sh_and_feeds_sudo() {
        // GIVEN John's R630 layout (install.sh in $HOME, checkout ~/helix),
        let s = build_update_script(
            "/home/cobble/install.sh",
            "/x/web-update.log",
            "/x/web-update.pid",
        );
        // WHEN the wrapper script is generated,
        // THEN it runs install.sh itself — never a reimplemented drill:
        assert!(
            s.contains("bash '/home/cobble/install.sh'"),
            "must run install.sh, not reimplement pull/build/install"
        );
        assert!(!s.contains("git pull"), "install.sh owns the pull");
        assert!(
            !s.contains("cargo build"),
            "install.sh owns the build (and the config hide/restore)"
        );
        // AND the password is read from stdin and fed to sudo -S, with
        // the keep-alive's sudo -n passed through untouched:
        assert!(s.contains("IFS= read -r HELIX_SUDO_PW"));
        assert!(s.contains("command sudo -S -p ''"));
        assert!(s.contains("command sudo \"$@\""));
        assert!(s.contains("export -f sudo"), "install.sh must inherit it");
        assert!(s.contains("unset HELIX_SUDO_PW"), "cleared after the run");
        // AND bookkeeping for the status endpoint is unchanged:
        assert!(s.contains("echo $$ > '/x/web-update.pid'"));
        assert!(s.contains(">> '/x/web-update.log' 2>&1"));
        assert!(s.contains("EXIT:"), "must leave an EXIT marker for the UI");
    }

    #[test]
    fn build_update_script_quotes_paths_safely() {
        // GIVEN paths with spaces and quotes,
        let s = build_update_script("/tmp/a b/install.sh", "/tmp/x'y.log", "/tmp/x.pid");
        // WHEN the script is generated,
        // THEN paths are single-quote-escaped for bash:
        assert!(s.contains("bash '/tmp/a b/install.sh'"));
        assert!(s.contains("cd '/tmp/a b'"));
        assert!(s.contains("'/tmp/x'\\''y.log'"));
    }

    #[test]
    fn sudo_password_shape_rejects_smuggling() {
        assert!(sudo_password_shape_ok("correct horse battery staple"));
        assert!(!sudo_password_shape_ok(""), "empty is no password");
        assert!(!sudo_password_shape_ok("a\nb"), "newline smuggles a line");
        assert!(!sudo_password_shape_ok("a\rb"));
        assert!(!sudo_password_shape_ok("a\0b"));
        assert!(!sudo_password_shape_ok(&"x".repeat(1025)));
    }

    #[test]
    #[cfg(unix)]
    fn check_sudo_password_maps_exit_status() {
        // /bin/true stands in for sudo accepting, /bin/false for rejecting;
        // both ignore stdin, which is exactly the NOPASSWD/early-exit case.
        assert!(check_sudo_password_with("/bin/true", "pw"));
        assert!(!check_sudo_password_with("/bin/false", "pw"));
        assert!(!check_sudo_password_with("/nonexistent/sudo", "pw"));
    }

    #[test]
    fn find_install_script_prefers_checkout_then_home() {
        let dir = std::env::temp_dir().join(format!("helix-ops-find-{}", std::process::id()));
        let repo = dir.join("helix");
        let home = dir.join("home");
        let _ = std::fs::create_dir_all(&repo);
        let _ = std::fs::create_dir_all(&home);
        // Neither present: None, and the endpoint refuses clearly.
        assert_eq!(find_install_script(&repo, Some(&home)), None);
        // Home only (John's R630 layout): found there.
        std::fs::write(home.join("install.sh"), "#!/usr/bin/env bash\n").unwrap();
        assert_eq!(
            find_install_script(&repo, Some(&home)),
            Some(home.join("install.sh"))
        );
        // Checkout-local wins when both exist.
        std::fs::write(repo.join("install.sh"), "#!/usr/bin/env bash\n").unwrap();
        assert_eq!(
            find_install_script(&repo, Some(&home)),
            Some(repo.join("install.sh"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end wrapper proof with a fake sudo: the password typed in
    /// the UI must reach every sudo call install.sh makes (including the
    /// final restart), the keep-alive `sudo -n` must pass through
    /// without -S, and the password must appear nowhere in the wrapper
    /// script file or the log.
    #[test]
    #[cfg(unix)]
    fn update_wrapper_feeds_password_to_install_sh_sudo_calls() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("helix-ops-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sudo_log = dir.join("sudo-calls.log");
        // Fake sudo: record argv; when -S is present, record the password
        // line it was fed. Never actually escalate anything.
        let fake_sudo = bin.join("sudo");
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\n\
             echo \"ARGS:$*\" >> \"$FAKE_SUDO_LOG\"\n\
             case \" $* \" in *\" -S \"*) IFS= read -r pw; echo \"PW:$pw\" >> \"$FAKE_SUDO_LOG\";; esac\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Fake install.sh shaped like John's: upfront sudo -v, keep-alive
        // tick, privileged install, final restart.
        let install = dir.join("install.sh");
        std::fs::write(
            &install,
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             sudo -v\n\
             sudo -n true\n\
             sudo ./target/release/installer\n\
             sudo systemctl restart helix\n\
             echo install-done\n",
        )
        .unwrap();
        let log = dir.join("web-update.log");
        let pid = dir.join("web-update.pid");
        let script = build_update_script(
            &install.to_string_lossy(),
            &log.to_string_lossy(),
            &pid.to_string_lossy(),
        );
        assert!(
            !script.contains("hunter2"),
            "password must never be written into the wrapper script"
        );
        let script_path = dir.join("web-update.sh");
        std::fs::write(&script_path, &script).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut child = std::process::Command::new("bash")
            .arg(&script_path)
            .env("PATH", path)
            .env("FAKE_SUDO_LOG", &sudo_log)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "hunter2").unwrap();
        assert!(child.wait().unwrap().success());
        let calls = std::fs::read_to_string(&sudo_log).unwrap();
        // Upfront -v, installer, and restart each got the password via -S:
        assert_eq!(calls.matches("PW:hunter2").count(), 3, "calls:\n{calls}");
        assert!(calls.contains("ARGS:-S -p  -v"), "calls:\n{calls}");
        assert!(
            calls.contains("ARGS:-S -p  systemctl restart helix"),
            "restart inside install.sh must be fed too:\n{calls}"
        );
        // The keep-alive tick passed through as plain sudo -n, unfed:
        assert!(calls.contains("ARGS:-n true"), "calls:\n{calls}");
        let log_text = std::fs::read_to_string(&log).unwrap();
        assert!(log_text.contains("install-done"), "log:\n{log_text}");
        assert!(log_text.contains("EXIT:0"), "log:\n{log_text}");
        assert!(
            !log_text.contains("hunter2"),
            "password must never reach the log"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_chars_returns_tail_and_respects_char_boundaries() {
        // GIVEN a temp file with multibyte content,
        let dir = std::env::temp_dir().join("helix-ops-test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("tail.txt");
        std::fs::write(&p, "héllo wörld — tail me").unwrap();
        // WHEN we take a short tail,
        let t = tail_chars(&p, 7);
        // THEN we get whole chars only, never a panic or a split rune:
        assert!(t.chars().count() <= 7);
        assert!(t.ends_with("tail me") || "héllo wörld — tail me".ends_with(&t));
        // AND a missing file yields empty, not a panic:
        assert_eq!(tail_chars(&dir.join("nope.txt"), 10), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Unix-only: process_alive is /proc-based; there is no /proc on Windows.
    #[test]
    #[cfg(unix)]
    fn process_alive_sees_own_pid_and_rejects_bogus() {
        // GIVEN our own pid and a bogus one,
        // WHEN checked,
        // THEN the live one reports alive and the bogus one dead:
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(u32::MAX));
    }

    #[test]
    fn read_pid_roundtrip() {
        // GIVEN a pid file,
        let dir = std::env::temp_dir().join("helix-ops-test2");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("test.pid");
        std::fs::write(&p, "12345\n").unwrap();
        // WHEN read back,
        // THEN we get the pid; garbage yields None:
        assert_eq!(read_pid(&p), Some(12345));
        std::fs::write(&p, "not-a-pid").unwrap();
        assert_eq!(read_pid(&p), None);
        assert_eq!(read_pid(&dir.join("missing.pid")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal router with just the ops endpoints, for HTTP contract tests.
    /// config_path doubles as the repo dir + log dir anchor.
    fn ops_test_app(auth_token: &str, anchor_dir: &str) -> Router {
        ops_test_app_tls(auth_token, anchor_dir, true)
    }

    fn ops_test_app_tls(auth_token: &str, anchor_dir: &str, tls_enabled: bool) -> Router {
        let bus = Arc::new(Bus::new());
        let (msg_tx, _rx) = broadcast::channel(16);
        let routines = Arc::new(RwLock::new(
            crate::cron::registry::RoutineRegistry::load_or_seed(
                std::env::temp_dir().join("helix-ops-test-routines.json"),
            ),
        ));
        let logging = LoggingConfig {
            chat_log: format!("{anchor_dir}/chat_log.md"),
            ..Default::default()
        };
        let state = AppState {
            bus,
            msg_tx,
            config_str: String::new(),
            config_path: format!("{anchor_dir}/config.toml"),
            backends_json: "[]".to_string(),
            logging,
            auth_token: auth_token.to_string(),
            tls_enabled,
            routines,
            inflight: Arc::new(Mutex::new(HashMap::new())),
            bus_forwarder_once: Arc::new(std::sync::OnceLock::new()),
        };
        Router::new()
            .route("/ops/update", post(ops_update))
            .route("/ops/update/status", get(ops_update_status))
            .route("/ops/usage", get(ops_usage))
            // Task 240: same middleware as production — the handlers themselves
            // no longer check the token.
            .route_layer(middleware::from_fn_with_state(
                Arc::new(auth_token.to_string()),
                require_web_token,
            ))
            .with_state(state)
    }

    #[tokio::test]
    async fn ops_endpoints_reject_missing_token() {
        // GIVEN a token is configured,
        use tower::ServiceExt;
        let dir = std::env::temp_dir().join("helix-ops-test3");
        let _ = std::fs::create_dir_all(&dir);
        let app = ops_test_app("s3cret", dir.to_str().unwrap());
        // WHEN each ops endpoint is hit without credentials,
        // THEN both reject with 401 (no side effects — the update job
        // never spawns, sudo never runs):
        for (method, uri) in [("POST", "/ops/update"), ("GET", "/ops/update/status")] {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── Mini-browser 2FA endpoints (tasks 350/355) ───────────────────────

    /// Build the browser route assembly used in `start_web_server`:
    /// both routes behind require_web_token, same as the ops endpoints.
    fn browser_test_app() -> Router {
        let token_state = Arc::new("s3cret".to_string());
        Router::new()
            .route("/browser/screenshot", get(browser_screenshot))
            .route("/browser/input", post(browser_input))
            .route_layer(middleware::from_fn_with_state(
                token_state,
                require_web_token,
            ))
            .with_state(())
    }

    #[tokio::test]
    async fn browser_endpoints_reject_missing_token() {
        // GIVEN a token is configured,
        use tower::ServiceExt;
        let app = browser_test_app();
        // WHEN each browser endpoint is hit without credentials,
        // THEN both reject with 401 (the screenshot handler never runs,
        // so no browser is started on an unauthenticated GET):
        for (method, uri) in [("GET", "/browser/screenshot"), ("POST", "/browser/input")] {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    r#"{"kind":"click","x":100,"y":100}"#,
                ))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn browser_endpoints_reject_wrong_token() {
        use tower::ServiceExt;
        let app = browser_test_app();
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/browser/screenshot")
            .header("authorization", "Bearer wrong-token")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn browser_input_authed_reaches_browser_layer() {
        // GIVEN an authed request with an unknown input kind,
        use tower::ServiceExt;
        let app = browser_test_app();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/browser/input")
            .header("content-type", "application/json")
            .header("authorization", "Bearer s3cret")
            .body(axum::body::Body::from(r#"{"kind":"bogus"}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // THEN the request reaches the browser layer (not 401, not a
        // 500): 503 when the browser is disabled in the test env, 400
        // when a browser session is up and rejects the kind. Either way
        // the body is JSON with ok:false.
        assert!(
            resp.status() == StatusCode::SERVICE_UNAVAILABLE
                || resp.status() == StatusCode::BAD_REQUEST,
            "unexpected status: {}",
            resp.status()
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["ok"], false);
    }

    // Unix-only: running-detection uses /proc-based process_alive; the ops update flow is Linux-only.
    #[tokio::test]
    #[cfg(unix)]
    async fn ops_update_status_polling_contract() {
        // GIVEN an authed app with an ops dir,
        use tower::ServiceExt;
        let dir = std::env::temp_dir().join("helix-ops-test4");
        let _ = std::fs::create_dir_all(&dir);
        let anchor = dir.to_str().unwrap().to_string();
        let app = ops_test_app("s3cret", &anchor);
        // NOTE: the endpoint resolves logs/ under the config anchor (task 188).
        let logs = dir.join("logs");
        let _ = std::fs::create_dir_all(&logs);
        let authed = |method: &str, uri: &str| {
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", "Bearer s3cret")
                .body(axum::body::Body::empty())
                .unwrap()
        };
        // WHEN no job has ever run,
        // THEN status reports not-running with an empty log tail:
        let resp = app
            .clone()
            .oneshot(authed("GET", "/ops/update/status"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["running"], false);
        assert_eq!(v["log_tail"], "");
        // WHEN a live pid + log exist (simulating a running job),
        std::fs::write(
            logs.join("web-update.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        std::fs::write(logs.join("web-update.log"), "building…\n").unwrap();
        let resp = app
            .clone()
            .oneshot(authed("GET", "/ops/update/status"))
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // THEN the contract reports running with the log tail:
        assert_eq!(v["running"], true);
        assert!(v["log_tail"].as_str().unwrap().contains("building"));
        // WHEN the pid is stale,
        std::fs::write(logs.join("web-update.pid"), "4294967295\n").unwrap();
        let resp = app
            .clone()
            .oneshot(authed("GET", "/ops/update/status"))
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // THEN running flips false but the log remains readable:
        assert_eq!(v["running"], false);
        assert!(v["log_tail"].as_str().unwrap().contains("building"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ops_update_refuses_without_password_tls_or_install_sh() {
        // GIVEN an authed app anchored in a temp dir with no install.sh
        // (and no ~/install.sh on the test box),
        use tower::ServiceExt;
        let dir = std::env::temp_dir().join(format!("helix-ops-test5-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let anchor = dir.to_str().unwrap().to_string();
        let post = |body: &'static str| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/ops/update")
                .header("authorization", "Bearer s3cret")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
                .unwrap()
        };
        // WHEN no password is sent, THEN 400 and nothing runs:
        let app = ops_test_app("s3cret", &anchor);
        let resp = app.clone().oneshot(post("{}")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // WHEN the listener is plain HTTP, THEN 403 — a sudo password
        // must never be accepted over a cleartext connection:
        let app_http = ops_test_app_tls("s3cret", &anchor, false);
        let resp = app_http
            .oneshot(post(r#"{"password":"hunter2"}"#))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // WHEN TLS is on and a password is sent but install.sh is
        // missing, THEN a structured 500 naming what was looked for —
        // and sudo is never invoked (the lookup happens first):
        let resp = app
            .oneshot(post(r#"{"password":"hunter2"}"#))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "install.sh not found");
        assert!(
            !body.windows(7).any(|w| w == b"hunter2"),
            "password must never be echoed back"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AppState with a realistic backends list for agent_status tests.
    fn status_test_state() -> AppState {
        let bus = Arc::new(Bus::new());
        let (msg_tx, _rx) = broadcast::channel(16);
        let routines = Arc::new(RwLock::new(
            crate::cron::registry::RoutineRegistry::load_or_seed(
                std::env::temp_dir().join("helix-status-test-routines.json"),
            ),
        ));
        AppState {
            bus,
            msg_tx,
            config_str: String::new(),
            config_path: String::new(),
            backends_json: serde_json::json!([
                {"id": "server", "label": "Ollama server", "kind": "ollama"},
                {"id": "desktop", "label": "Ollama desktop", "kind": "ollama"},
                {"id": "gemini", "label": "Gemini", "kind": "gemini"},
            ])
            .to_string(),
            logging: LoggingConfig::default(),
            auth_token: String::new(),
            tls_enabled: true,
            routines,
            inflight: Arc::new(Mutex::new(HashMap::new())),
            bus_forwarder_once: Arc::new(std::sync::OnceLock::new()),
        }
    }

    fn bus_msg(data: serde_json::Value) -> Message {
        Message {
            to: "web_interface".to_string(),
            from: "cpu".to_string(),
            data: data.to_string(),
            timestamp: get_timestamp(),
        }
    }

    #[test]
    fn bridge_forwards_chat_token_incremental() {
        // Task 238: GIVEN a streaming token from the CPU,
        let state = status_test_state();
        let msg = bus_msg(serde_json::json!({
            "type": "chat_token",
            "correlation_id": 4242,
            "token": "Hello",
        }));
        // WHEN it crosses the bridge,
        let (out, dirty) = bridge_out_message(&msg, &state.inflight);
        // THEN it becomes an incremental WS message (no inflight churn):
        let text = out.expect("chat_token must forward");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["type"], "chat_token");
        assert_eq!(v["token"], "Hello");
        assert_eq!(v["correlation_id"], 4242);
        assert!(!dirty);
        // AND empty tokens are dropped:
        let empty = bus_msg(serde_json::json!({
            "type": "chat_token",
            "correlation_id": 4242,
            "token": "",
        }));
        assert!(bridge_out_message(&empty, &state.inflight).0.is_none());
    }

    #[test]
    fn agent_status_snapshot_has_backends_activity_and_subagents() {
        use crate::agents::subagent_registry as reg;
        // Hold the shared registry test lock: parallel tests reset the
        // process-global registry and would clear our row mid-test.
        let _t = reg::test_lock();
        // GIVEN one working sub-agent and one in-flight request on "server":
        reg::reset_for_tests();
        reg::register(reg::SubagentRecord::new(
            "test-ws-snap-1".to_string(),
            "local",
            "builder",
            "build the widget",
        ));
        let state = status_test_state();
        state
            .inflight
            .lock()
            .unwrap()
            .insert(4242, ("server".to_string(), get_timestamp()));

        // WHEN we build the snapshot,
        let v: serde_json::Value = serde_json::from_str(&agent_status_snapshot(&state)).unwrap();

        // THEN the shape matches the UI contract: every backend carries an
        // activity flag and the live sub-agent row is present:
        assert_eq!(v["type"], "agent_status");
        let backends = v["backends"].as_array().unwrap();
        assert_eq!(backends.len(), 3);
        let activity = |id: &str| {
            backends.iter().find(|b| b["id"] == id).unwrap()["activity"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(activity("server"), "working");
        assert_eq!(activity("desktop"), "idle");
        assert_eq!(activity("gemini"), "idle");
        let subs = v["subagents"].as_array().unwrap();
        let me = subs.iter().find(|s| s["id"] == "test-ws-snap-1").unwrap();
        assert_eq!(me["status"], "working");
        assert_eq!(me["role_hint"], "builder");
        assert_eq!(me["task_summary"], "build the widget");
        reg::reset_for_tests();
    }

    #[test]
    fn agents_status_counts_running_from_registry() {
        use crate::agents::subagent_registry as reg;
        let _t = reg::test_lock();
        reg::reset_for_tests();
        reg::register(reg::SubagentRecord::new(
            "test-api-1".to_string(),
            "local",
            "builder",
            "run it",
        ));
        let v = agents_status_value(&status_test_state());
        assert!(v["running"].as_u64().unwrap() >= 1);
        assert!(
            v["subagents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["id"] == "test-api-1" && s["status"] == "working")
        );
        assert!(v["generated_at_ms"].as_u64().unwrap() > 0);
        // Defined agents ride along with an idle/working status each,
        // and the counts agree with the list:
        let defined = v["defined_agents"].as_array().unwrap();
        assert_eq!(v["defined"].as_u64().unwrap(), defined.len() as u64);
        assert!(
            defined
                .iter()
                .all(|a| a["status"] == "idle" || a["status"] == "working")
        );
        assert_eq!(
            v["idle_defined"].as_u64().unwrap(),
            defined.iter().filter(|a| a["status"] == "idle").count() as u64
        );
        reg::reset_for_tests();
    }

    #[test]
    fn roster_merges_persona_and_registry_only_agents() {
        let persona = vec![(
            "gmail-monitor".to_string(),
            "Sergeant Trace".to_string(),
            "".to_string(),
        )];
        let subs = vec![
            json!({"role_hint":"quartermaster","status":"done","task_summary":"Check the Gmail inbox","started_at_ms":10}),
            json!({"role_hint":"quartermaster","status":"working","task_summary":"Check the Gmail inbox again","started_at_ms":20}),
            json!({"role_hint":"builder","status":"done","task_summary":"build it","started_at_ms":5}),
            json!({"role_hint":"gmail-monitor","status":"done","task_summary":"trace","started_at_ms":7}),
        ];
        let roster = merge_agent_roster(&persona, &subs);
        assert_eq!(roster.len(), 3);
        let q = roster
            .iter()
            .find(|a| a["role"] == "quartermaster")
            .unwrap();
        assert_eq!(q["name"], "Quartermaster");
        assert_eq!(q["status"], "working");
        assert_eq!(q["has_persona"], false);
        assert_eq!(q["history_count"], 2);
        assert_eq!(q["last_task"], "Check the Gmail inbox again");
        let t = roster
            .iter()
            .find(|a| a["role"] == "gmail-monitor")
            .unwrap();
        assert_eq!(t["name"], "Sergeant Trace");
        assert_eq!(t["has_persona"], true);
        assert_eq!(roster[0]["role"], "quartermaster"); // working first
    }

    #[test]
    fn roster_dedupes_registry_display_name_into_persona() {
        let persona = vec![(
            "chat-task-read".to_string(),
            "Corporal Vera".to_string(),
            "".to_string(),
        )];
        let subs = vec![
            json!({"role_hint":"Corporal Vera","status":"done","task_summary":"say hello","started_at_ms":10}),
            json!({"role_hint":"chat-task-read","status":"working","task_summary":"read task","started_at_ms":20}),
        ];
        let roster = merge_agent_roster(&persona, &subs);
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0]["role"], "chat-task-read");
        assert_eq!(roster[0]["name"], "Corporal Vera");
        assert_eq!(roster[0]["has_persona"], true);
        assert_eq!(roster[0]["history_count"], 2);
        assert_eq!(roster[0]["status"], "working");
        assert_eq!(roster[0]["last_task"], "read task");
        // Stray duplicate persona file (corporal-vera.md beside
        // chat-task-read.md) still yields one Vera row:
        let persona = vec![
            (
                "chat-task-read".to_string(),
                "Corporal Vera".to_string(),
                "".to_string(),
            ),
            (
                "corporal-vera".to_string(),
                "Corporal Vera".to_string(),
                "".to_string(),
            ),
        ];
        let roster = merge_agent_roster(&persona, &subs);
        assert_eq!(roster.len(), 1, "{roster:?}");
        assert_eq!(roster[0]["role"], "chat-task-read");
        assert_eq!(roster[0]["history_count"], 2);
    }

    #[test]
    fn roster_one_row_per_crew_member_despite_aliases() {
        // John's 2026-12-21 roster: Vera twice, Lance beside Loop
        // Drafter, Trace beside Loop Worker, Intelligence Specialist
        // beside Sentinel. Persona files (old-default names plus
        // stray alias files) UNION alias registry runs must merge to
        // one row per person with counts/task text folded in.
        let persona = vec![
            (
                "colonel-rook".to_string(),
                "Colonel Rook".to_string(),
                "".to_string(),
            ),
            (
                "chat-task-read".to_string(),
                "Corporal Vera".to_string(),
                "".to_string(),
            ),
            (
                "corporal-vera".to_string(),
                "Corporal Vera".to_string(),
                "".to_string(),
            ),
            (
                "corporal-radar".to_string(),
                "Corporal Radar".to_string(),
                "".to_string(),
            ),
            (
                "sentinel".to_string(),
                "Sentinel".to_string(),
                "".to_string(),
            ),
            (
                "intelligence-specialist".to_string(),
                "Intelligence Specialist".to_string(),
                "".to_string(),
            ),
            (
                "loop-drafter".to_string(),
                "Loop Drafter".to_string(),
                "".to_string(),
            ),
            (
                "private-lance".to_string(),
                "Private Lance".to_string(),
                "".to_string(),
            ),
            (
                "gmail-monitor".to_string(),
                "Sergeant Trace".to_string(),
                "".to_string(),
            ),
            (
                "sergeant-trace".to_string(),
                "Sergeant Trace".to_string(),
                "".to_string(),
            ),
        ];
        let subs = vec![
            json!({"role_hint":"Corporal Vera","status":"done","task_summary":"mess hall drop-by","started_at_ms":10}),
            json!({"role_hint":"chat-task-read","status":"done","task_summary":"read task","started_at_ms":20}),
            json!({"role_hint":"Private Lance","status":"done","task_summary":"mess hall drop-by","started_at_ms":30}),
            json!({"role_hint":"Sergeant Trace","status":"working","task_summary":"mess hall drop-by","started_at_ms":40}),
            json!({"role_hint":"Intelligence Specialist","status":"done","task_summary":"watch","started_at_ms":50}),
            json!({"role_hint":"sentinel","status":"done","task_summary":"sentinel watch","started_at_ms":60}),
        ];
        let roster = merge_agent_roster(&persona, &subs);
        assert_eq!(roster.len(), 6, "{roster:?}");
        let by_role = |role: &str| roster.iter().find(|a| a["role"] == role).unwrap().clone();
        assert_eq!(by_role("chat-task-read")["name"], "Corporal Vera");
        assert_eq!(by_role("chat-task-read")["history_count"], 2);
        assert_eq!(by_role("chat-task-read")["last_task"], "read task");
        assert_eq!(by_role("loop-drafter")["name"], "Private Lance");
        assert_eq!(by_role("loop-drafter")["history_count"], 1);
        assert_eq!(by_role("gmail-monitor")["name"], "Sergeant Trace");
        assert_eq!(by_role("gmail-monitor")["status"], "working");
        assert_eq!(by_role("sentinel")["name"], "Sentinel");
        assert_eq!(by_role("sentinel")["history_count"], 2);
        assert_eq!(by_role("sentinel")["last_task"], "sentinel watch");
        assert!(roster.iter().all(|a| a["has_persona"] == true));
        // Every crew row carries its specialty:
        for role in [
            "colonel-rook",
            "chat-task-read",
            "corporal-radar",
            "sentinel",
            "loop-drafter",
            "gmail-monitor",
        ] {
            assert_eq!(
                by_role(role)["specialty"],
                crate::persona::specialty_for_role(role).unwrap(),
                "{role} specialty"
            );
        }
        assert!(
            by_role("sentinel")["specialty"]
                .as_str()
                .unwrap()
                .contains("intelligence")
        );
    }

    #[test]
    fn bridge_forwards_subagent_event_as_is() {
        // GIVEN a subagent_event bus message,
        let msg = bus_msg(serde_json::json!({
            "type": "subagent_event",
            "event": "spawned",
            "subagent": {"id": "subagent-abc", "status": "working"},
        }));
        let inflight = Arc::new(Mutex::new(HashMap::new()));

        // WHEN it crosses the bridge,
        let (out, dirty) = bridge_out_message(&msg, &inflight);

        // THEN it is forwarded byte-identical, with no side effects:
        assert_eq!(out.as_deref(), Some(msg.data.as_str()));
        assert!(!dirty);
    }

    #[test]
    fn bridge_retires_inflight_on_response_and_flips_activity() {
        use crate::agents::subagent_registry as reg;
        let _t = reg::test_lock();
        // GIVEN backend "desktop" marked working by an in-flight request:
        let state = status_test_state();
        state
            .inflight
            .lock()
            .unwrap()
            .insert(777, ("desktop".to_string(), get_timestamp()));
        let before: serde_json::Value =
            serde_json::from_str(&agent_status_snapshot(&state)).unwrap();
        let activity_of = |v: &serde_json::Value, id: &str| {
            v["backends"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["id"] == id)
                .unwrap()["activity"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(activity_of(&before, "desktop"), "working");

        // WHEN its llm_output response (carrying the correlation_id) crosses
        // the bridge,
        let msg = bus_msg(serde_json::json!({
            "type": "llm_output",
            "correlation_id": 777u64,
            "msg": "done thinking",
        }));
        let (out, dirty) = bridge_out_message(&msg, &state.inflight);

        // THEN the payload keeps the correlation_id, the entry is retired,
        // and the next snapshot flips the backend back to idle:
        assert!(dirty);
        let v: serde_json::Value = serde_json::from_str(&out.unwrap()).unwrap();
        assert_eq!(v["type"], "llm_output");
        assert_eq!(v["correlation_id"], 777);
        assert_eq!(v["data"], "done thinking");
        assert!(!state.inflight.lock().unwrap().contains_key(&777));
        let after: serde_json::Value =
            serde_json::from_str(&agent_status_snapshot(&state)).unwrap();
        assert_eq!(activity_of(&after, "desktop"), "idle");
        reg::reset_for_tests();
    }

    #[test]
    fn bridge_forwards_unmatched_response_without_retiring() {
        // GIVEN an empty in-flight set,
        let inflight = Arc::new(Mutex::new(HashMap::new()));

        // WHEN an llm_output with an unknown correlation_id crosses,
        let msg = bus_msg(serde_json::json!({
            "type": "llm_output",
            "correlation_id": 999u64,
            "msg": "hi",
        }));
        let (out, dirty) = bridge_out_message(&msg, &inflight);

        // THEN it still forwards (the UI wants the text), but nothing is
        // retired and no status re-broadcast is requested:
        assert!(out.is_some());
        assert!(!dirty);
        assert!(inflight.lock().unwrap().is_empty());
    }

    #[test]
    fn bridge_tags_llm_output_with_backend() {
        // Each chat reply must say WHO answered (server / desktop /
        // gemini), per turn — the UI reads `backend`, not `from`, so the
        // label survives even when the sender is the raw bus name.
        let inflight = Arc::new(Mutex::new(HashMap::new()));
        let cases = [
            ("ollama_server", "server"),
            ("ollama_desktop", "desktop"),
            ("gemini", "gemini"),
            ("cobblejr", "cobble-jr"),
            // Anything that is not a backend reads as Helix, never "cpu".
            ("cpu", "helix"),
            ("ollama_unknown", "helix"),
        ];
        for (from, want) in cases {
            let msg = Message {
                to: "web_interface".to_string(),
                from: from.to_string(),
                data: serde_json::json!({
                    "type": "llm_output",
                    "correlation_id": 1u64,
                    "msg": "hi",
                })
                .to_string(),
                timestamp: get_timestamp(),
            };
            let (out, _) = bridge_out_message(&msg, &inflight);
            let v: serde_json::Value = serde_json::from_str(&out.unwrap()).unwrap();
            assert_eq!(v["type"], "llm_output");
            assert_eq!(v["backend"], want, "from={from} must tag backend={want}");
            // `from` itself is still forwarded unchanged.
            assert_eq!(v["from"], from);
        }
    }

    #[test]
    fn cobblejr_backend_list_appends_last_and_routes_explicit_only() {
        // Task 426: the picker lists cobble-jr AFTER gemini, and only an
        // explicit "cobble-jr" pick routes to the dispatch topic — the
        // empty-llm fallback takes the FIRST backend, never cobble-jr.
        let ollama = [
            OllamaConfig {
                name: "server".to_string(),
                kind: None,
                label: None,
                url: "http://192.168.1.149:11434".to_string(),
                model: "gpt-oss:20b".to_string(),
            },
            OllamaConfig {
                name: "desktop".to_string(),
                kind: Some("openai".to_string()),
                label: None,
                url: "http://192.168.1.196:8080".to_string(),
                model: "gemma-4-26b".to_string(),
            },
        ];
        let list = build_backend_list(&ollama);
        let ids: Vec<&str> = list
            .iter()
            .map(|b| b["id"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(ids, ["server", "desktop", "gemini", "cobble-jr"]);
        // Tasks 441/447: label/kind follow config, never hard-coded Ollama.
        assert_eq!(list[0]["label"], "Ollama server");
        assert_eq!(list[0]["kind"], "ollama");
        assert_eq!(list[1]["label"], "llama.cpp desktop");
        assert_eq!(list[1]["kind"], "openai");
        assert_eq!(list[3]["label"], "Cobble jr");
        assert_eq!(list[3]["kind"], "hub");

        assert_eq!(route_llm_to_bus_topic("cobble-jr", "server"), "cobblejr");
        assert_eq!(route_llm_to_bus_topic("gemini", "server"), "gemini");
        assert_eq!(route_llm_to_bus_topic("server", "server"), "ollama_server");
        assert_eq!(
            route_llm_to_bus_topic("desktop", "server"),
            "ollama_desktop"
        );
        // Empty pick falls back to the FIRST backend — never cobble-jr,
        // even though it is a valid picker id.
        assert_eq!(route_llm_to_bus_topic("", "server"), "ollama_server");
        assert_ne!(route_llm_to_bus_topic("", "server"), "cobblejr");
        // An unknown pick is an Ollama topic, never a silent fallback
        // to another backend (the bus then reports no subscriber).
        assert_eq!(route_llm_to_bus_topic("nope", "server"), "ollama_nope");
    }

    #[test]
    fn config_backends_canonical_and_ollama_alias_merge() {
        let base = "[helix]\nname='Helix'\n[heartbeat]\ninterval_seconds=300\n";
        // Canonical only.
        let cfg = parse_config(&format!(
            "{base}[[backends]]\nname='desktop'\nurl='http://x:8080'\nmodel='m'\nkind='openai'\n"
        ));
        let merged = cfg.merged_backends();
        assert_eq!(merged.len(), 1);
        assert_eq!(build_backend_list(&merged)[0]["label"], "llama.cpp desktop");
        // Deprecated alias only.
        let cfg = parse_config(&format!(
            "{base}[[ollama]]\nname='server'\nurl='http://x:11434'\nmodel='m'\n"
        ));
        assert_eq!(cfg.merged_backends().len(), 1);
        // Both: canonical first, duplicate name keeps canonical.
        let cfg = parse_config(&format!(
            "{base}[[ollama]]\nname='desktop'\nurl='http://old'\nmodel='old'\n\
             [[backends]]\nname='desktop'\nurl='http://x:8080'\nmodel='m'\nkind='openai'\n"
        ));
        let merged = cfg.merged_backends();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].url, "http://x:8080");
    }

    #[test]
    fn bridge_tags_artifact_with_backend() {
        // Task 337: artifact messages forward with the backend label stamped
        // (same rule as llm_output), url/kind/title preserved, no in-flight
        // retire; a malformed artifact (empty url) is dropped.
        let inflight = Arc::new(Mutex::new(HashMap::new()));
        let msg = bus_msg(json!({
            "type": "artifact",
            "url": "/artifacts/network_map-20261115-0236.svg",
            "kind": "svg",
            "title": "Network Map",
        }));
        let msg = Message {
            from: "ollama_desktop".to_string(),
            ..msg
        };
        let (out, dirty) = bridge_out_message(&msg, &inflight);
        assert!(!dirty, "artifact must not retire in-flight entries");
        let out = out.expect("well-formed artifact must forward");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["type"], "artifact");
        assert_eq!(v["backend"], "desktop");
        assert_eq!(v["from"], "ollama_desktop");
        assert_eq!(v["url"], "/artifacts/network_map-20261115-0236.svg");
        assert_eq!(v["kind"], "svg");
        assert_eq!(v["title"], "Network Map");

        let empty = bus_msg(json!({
            "type": "artifact",
            "url": "",
            "kind": "svg",
            "title": "Network Map",
        }));
        let (out, _) = bridge_out_message(&empty, &inflight);
        assert!(out.is_none(), "artifact with empty url must be dropped");
    }

    #[tokio::test]
    async fn serve_artifact_serves_file_with_content_type() {
        // Task 336: a file written by create_artifact is served
        // byte-identical with the right Content-Type; traversal and
        // missing files are rejected. Removes only its own probe file,
        // never the shared artifacts/ dir, so parallel artifact tests
        // cannot race on dir removal.
        use axum::body::to_bytes;
        let written = crate::tools::file_tools::create_artifact(&json!({
            "kind": "text",
            "title": "Serve Artifact Probe",
            "content": "probe-content",
        }));
        assert!(
            written.starts_with("✅ Artifact saved: /artifacts/"),
            "got: {}",
            written
        );
        let name = written
            .strip_prefix("✅ Artifact saved: /artifacts/")
            .and_then(|r| r.split(" (").next())
            .expect("artifact result shape")
            .to_string();
        let path = format!("artifacts/{}", name);
        let resp = serve_artifact(AxumPath(name)).await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8")
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"probe-content");
        let _ = std::fs::remove_file(&path);

        // Traversal: 400, never the file outside artifacts/.
        let resp = serve_artifact(AxumPath("../example.config.toml".to_string()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = serve_artifact(AxumPath("..".to_string()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Missing: 404.
        let resp = serve_artifact(AxumPath("no_such_artifact_xyz.txt".to_string()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // ── Task 342: vendored mermaid.js ──────────────────────────────────

    #[tokio::test]
    async fn serve_mermaid_returns_vendored_bundle_as_javascript() {
        // The /mermaid.min.js route serves the pinned bundle baked in at
        // compile time, same-origin, with a JS content type.
        use axum::body::to_bytes;
        let resp = serve_mermaid().await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/javascript")
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(
            body.len() > 1_000_000,
            "vendored bundle must be the full build, got {} bytes",
            body.len()
        );
        let text = std::str::from_utf8(&body).expect("bundle is UTF-8");
        assert!(
            text.contains("globalThis.mermaid"),
            "bundle must set the global mermaid object"
        );
    }

    #[test]
    fn main_html_loads_vendored_mermaid_and_wires_the_renderer() {
        // The page pulls the lib from the same origin (no CDN) and
        // appendChat splits mermaid fences for inline rendering.
        assert!(
            MAIN_HTML.contains(r#"<script src="/mermaid.min.js"></script>"#),
            "page must load the vendored bundle"
        );
        assert!(
            MAIN_HTML.contains("appendChatSegments"),
            "appendChat must call the segment renderer"
        );
        assert!(
            MAIN_HTML.contains("securityLevel: \"strict\""),
            "mermaid must initialize with strict security"
        );
        assert!(
            !MAIN_HTML.contains("unpkg.com") && !MAIN_HTML.contains("cdn.jsdelivr"),
            "page must not reference a CDN for mermaid"
        );
    }

    #[test]
    fn main_html_speak_uses_subagent_voice_not_backend() {
        // Task 430 regression: Corporal Vera reply relayed by desktop
        // replayed in desktop voice. Speak/autoplay must resolve the
        // agent from the sub-agent report, not the backend sender.
        assert!(MAIN_HTML.contains("function voiceAgentForReply"));
        assert!(MAIN_HTML.contains("agent: voiceAgent"));
        assert!(MAIN_HTML.contains("lastUserText"));
        assert!(!MAIN_HTML.contains("agent: sender"));
    }

    // Unix-only: the symlink is only created on Unix (#[cfg(unix)]); Windows symlinks need privileges and behave differently.
    #[tokio::test]
    #[cfg(unix)]
    async fn serve_artifact_rejects_symlink_escape() {
        // Task 336: a symlink inside artifacts/ pointing outside must not
        // serve the target.
        let _ = std::fs::create_dir_all("artifacts");
        let link = "artifacts/serve_artifact_escape_link";
        let _ = std::fs::remove_file(link);
        #[cfg(unix)]
        std::os::unix::fs::symlink("../example.config.toml", link).unwrap();
        let resp = serve_artifact(AxumPath("serve_artifact_escape_link".to_string()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_file(link);
    }

    // ── /support commands (task 257, SYSADMIN-01) ─────────────────────────

    fn support_test_env(name: &str) -> crate::tools::subagent_tool::TestEnvGuard {
        let guard = crate::tools::subagent_tool::test_env_lock();
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        crate::support_watch::override_runtime_dir_for_tests(dir);
        crate::mcp_client::clear_test_overrides();
        guard
    }

    fn stage_one(body: &str) -> crate::support_watch::drafts::SupportDraft {
        let msg = crate::support_watch::IncomingMail {
            id: "m-cmd-1".into(),
            from: "customer@example.com".into(),
            subject: "help".into(),
            snippet: "x".into(),
        };
        crate::support_watch::drafts::stage_draft(&msg, body, vec![]).unwrap()
    }

    #[test]
    fn support_drafts_lists_staged() {
        let _g = support_test_env("helix-support-cmd-list");
        stage_one("Try rebooting.");
        let out = handle_slash_command("/support drafts");
        assert!(out.contains("Support drafts (1)"), "unexpected: {out}");
        assert!(
            out.contains("Try rebooting."),
            "full body must be visible: {out}"
        );
    }

    #[test]
    fn support_approve_then_send_flow() {
        let _g = support_test_env("helix-support-cmd-flow");
        crate::mcp_client::override_tool_definitions_for_tests(vec![serde_json::json!(
            {"type":"function","function":{"name":"mcp__mail__send_message","description":"send","parameters":{}}}
        )]);
        crate::mcp_client::stub_try_execute_for_tests("mcp__mail__send_message", "queued");
        let d = stage_one("Draft body here.");
        // Approve does NOT send:
        let out = handle_slash_command(&format!("/support approve {}", d.id));
        assert!(
            out.contains("approved") && out.contains("NOT been sent"),
            "unexpected: {out}"
        );
        // Send works only after approval:
        let out = handle_slash_command(&format!("/support send {}", d.id));
        assert!(out.contains("sent to"), "unexpected: {out}");
    }

    #[test]
    fn support_send_without_approve_refused() {
        let _g = support_test_env("helix-support-cmd-noauto");
        let d = stage_one("Not yet reviewed.");
        let out = handle_slash_command(&format!("/support send {}", d.id));
        assert!(
            out.contains("not approved"),
            "unapproved send must be refused: {out}"
        );
    }

    #[test]
    fn support_discard_and_unknown_ids() {
        let _g = support_test_env("helix-support-cmd-discard");
        let d = stage_one("Discard me.");
        let out = handle_slash_command(&format!("/support discard {}", d.id));
        assert!(out.contains("discarded"), "unexpected: {out}");
        let out = handle_slash_command("/support approve nope-nope");
        assert!(out.contains("unknown draft"), "unexpected: {out}");
        let out = handle_slash_command("/support bogus");
        assert!(out.contains("Usage: /support"), "unexpected: {out}");
    }

    #[test]
    fn known_slash_commands_never_reach_the_model() {
        // Task 446: /emotion typed in chat is a system command.
        assert!(is_known_slash_command("/emotion"));
        assert!(is_known_slash_command("  /Emotion  "));
        assert!(is_known_slash_command("/help"));
        assert!(is_known_slash_command("/support drafts"));
        assert!(is_known_slash_command("/updates list"));
        // Ordinary chat, paths, and unknown slash text stay chat.
        assert!(!is_known_slash_command("hello /emotion"));
        // Addressing prefix pasted with the command (2026-12-19 drill).
        assert!(is_known_slash_command("Helix: /emotion"));
        assert!(is_known_slash_command("helix, /emotion"));
        assert_eq!(
            normalize_slash_command("Helix: /emotion").as_deref(),
            Some("/emotion")
        );
        assert!(!is_known_slash_command("Helix: hello"));
        assert!(!is_known_slash_command("Helix: /unknownverb"));
        assert!(!is_known_slash_command("/home/cobble/helix"));
        assert!(!is_known_slash_command("/unknownverb"));
        assert!(!is_known_slash_command(""));
        // The web UI routes slash text as slash_cmd, not chat.
        let html = include_str!("static/index.html");
        assert!(html.contains(r#"type: "slash_cmd", cmd: slash"#));
    }

    #[test]
    fn support_help_lists_commands() {
        let _g = support_test_env("helix-support-cmd-help");
        let out = handle_slash_command("/help");
        assert!(out.contains("/support drafts"), "unexpected: {out}");
        assert!(out.contains("/support send <id>"), "unexpected: {out}");
    }

    // ── WS auth gate (task 313) ─────────────────────────────────────────────
    //
    // Drives the real /ws endpoint over a live socket and enumerates every
    // mutating WS arm. An unauthenticated client is rejected with no state
    // change; after {"type":"auth"} the newly gated arms work again. `chat`
    // is deliberately NOT in the list — gating it is a product decision
    // John has not made. config_save / manifest_save are negative-only:
    // their positive paths write files and were already gated before this
    // change, so there is nothing new to prove on the happy path.

    const WS_AUTH_TOKEN: &str = "ws-auth-test-token";
    const WS_AUTH_NOT_AUTHED: &str = "Not authenticated";

    type WsAuthStream = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// Unique temp path per process, so parallel `cargo test` runs never
    /// share a routines/config file.
    fn ws_auth_tmp_path(suffix: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("helix-ws-auth-{}-{suffix}", std::process::id()))
    }

    /// Test AppState: a token IS configured, routines + config live in temp
    /// files. Nothing points at the real tree. `tag` keeps the temp files
    /// unique per test — the paths are per-process, so two WS tests running
    /// in parallel in one process would otherwise share (and delete) each
    /// other's files.
    fn ws_auth_test_state(tag: &str) -> (AppState, std::path::PathBuf, std::path::PathBuf) {
        let routines_path = ws_auth_tmp_path(&format!("{tag}-routines.json"));
        let config_path = ws_auth_tmp_path(&format!("{tag}-config.toml"));
        // Sentinel content: the config_save negative test asserts this exact
        // text survives an unauthenticated save attempt.
        let _ = std::fs::write(&config_path, "[web]\nport = 8443\n");
        let bus = Arc::new(Bus::new());
        let (msg_tx, _rx) = broadcast::channel(100);
        let routines = Arc::new(RwLock::new(
            crate::cron::registry::RoutineRegistry::load_or_seed(routines_path.clone()),
        ));
        let state = AppState {
            bus,
            msg_tx,
            config_str: String::new(),
            config_path: config_path.to_string_lossy().to_string(),
            backends_json: "[]".to_string(),
            logging: LoggingConfig::default(),
            auth_token: WS_AUTH_TOKEN.to_string(),
            tls_enabled: true,
            routines,
            inflight: Arc::new(Mutex::new(HashMap::new())),
            bus_forwarder_once: Arc::new(std::sync::OnceLock::new()),
        };
        (state, routines_path, config_path)
    }

    /// Deletes CWD system_manifest.md on drop if the test created it.
    /// handle_ws writes a default manifest on connect when none exists, and
    /// this test must not leave repo dirt behind.
    struct WsAuthManifestGuard {
        existed_before: bool,
    }

    impl WsAuthManifestGuard {
        fn new() -> Self {
            Self {
                existed_before: std::path::Path::new("system_manifest.md").exists(),
            }
        }
    }

    impl Drop for WsAuthManifestGuard {
        fn drop(&mut self) {
            if !self.existed_before {
                let _ = std::fs::remove_file("system_manifest.md");
            }
        }
    }

    /// Drain the connect burst (config, manifest, backends, agent_status,
    /// log). Reads until 300ms pass with no message; leftovers are harmless
    /// because read_until skips non-matching types.
    async fn ws_auth_drain(ws: &mut WsAuthStream) {
        use futures_util::StreamExt;
        while let Ok(Some(Ok(_))) =
            tokio::time::timeout(std::time::Duration::from_millis(300), ws.next()).await
        {}
    }

    /// Send one JSON message on the socket.
    async fn ws_auth_send(ws: &mut WsAuthStream, payload: serde_json::Value) {
        use futures_util::SinkExt;
        ws.send(tokio_tungstenite::tungstenite::Message::text(
            payload.to_string(),
        ))
        .await
        .expect("WS send failed");
    }

    /// Read text messages until one of type `want` arrives (other traffic —
    /// connect leftovers, agent_status, bus echoes — is skipped). Fails the
    /// test on timeout instead of hanging the suite.
    async fn ws_auth_read_until(ws: &mut WsAuthStream, want: &str) -> serde_json::Value {
        use futures_util::StreamExt;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for a WS message of type {want}"
            );
            let msg = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
                .await
                .expect("WS read timed out")
                .expect("WS stream ended")
                .expect("WS read error");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = msg
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                && val["type"].as_str() == Some(want)
            {
                return val;
            }
        }
    }

    #[tokio::test]
    async fn ws_mutating_arms_require_auth() {
        // GIVEN a token is configured and the server is up on a live socket:
        let _manifest_guard = WsAuthManifestGuard::new();
        let (state, routines_path, config_path) = ws_auth_test_state("auth");
        let routines = state.routines.clone();
        let app = Router::new()
            .route("/ws", get(ws_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .expect("WS connect");
        ws_auth_drain(&mut ws).await;

        // A seeded routine to toggle / update / delete.
        let (seed_id, seed_enabled, seed_name) = {
            let reg = routines.read().await;
            let r = reg.list().first().expect("a seeded routine");
            (r.id.clone(), r.enabled, r.name.clone())
        };

        // WHEN an unauthenticated client sends each mutating message,
        // THEN it is rejected and nothing changes.

        // routine_toggle
        ws_auth_send(
            &mut ws,
            json!({"type": "routine_toggle", "id": seed_id, "enabled": !seed_enabled}),
        )
        .await;
        let reply = ws_auth_read_until(&mut ws, "routine_status").await;
        assert_eq!(reply["ok"], false, "toggle must be rejected: {reply}");
        assert!(
            reply["msg"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "rejection must say why: {reply}"
        );
        assert_eq!(
            routines
                .read()
                .await
                .list()
                .iter()
                .find(|r| r.id == seed_id)
                .expect("seed routine still present")
                .enabled,
            seed_enabled,
            "rejected toggle must not change state"
        );

        // routine_create
        ws_auth_send(
            &mut ws,
            json!({"type": "routine_create", "name": "ws-auth-probe", "schedule": "daily 03:00", "agent_role": "", "task": "probe", "backend": "auto", "enabled": true}),
        )
        .await;
        let reply = ws_auth_read_until(&mut ws, "routine_saved").await;
        assert_eq!(reply["ok"], false, "create must be rejected: {reply}");
        assert!(
            reply["msg"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "rejection must say why: {reply}"
        );
        assert!(
            routines
                .read()
                .await
                .list()
                .iter()
                .all(|r| r.name != "ws-auth-probe"),
            "rejected create must not add a routine"
        );

        // routine_update
        ws_auth_send(
            &mut ws,
            json!({"type": "routine_update", "id": seed_id, "name": "renamed-by-probe"}),
        )
        .await;
        let reply = ws_auth_read_until(&mut ws, "routine_saved").await;
        assert_eq!(reply["ok"], false, "update must be rejected: {reply}");
        assert!(
            reply["msg"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "rejection must say why: {reply}"
        );
        assert_eq!(
            routines
                .read()
                .await
                .list()
                .iter()
                .find(|r| r.id == seed_id)
                .expect("seed routine still present")
                .name,
            seed_name,
            "rejected update must not change state"
        );

        // routine_delete
        ws_auth_send(&mut ws, json!({"type": "routine_delete", "id": seed_id})).await;
        let reply = ws_auth_read_until(&mut ws, "routine_status").await;
        assert_eq!(reply["ok"], false, "delete must be rejected: {reply}");
        assert!(
            reply["msg"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "rejection must say why: {reply}"
        );
        assert!(
            routines.read().await.list().iter().any(|r| r.id == seed_id),
            "rejected delete must not remove the routine"
        );

        // config_save (negative only — see the header comment)
        let config_before = std::fs::read_to_string(&config_path).expect("read temp config");
        ws_auth_send(
            &mut ws,
            json!({"type": "config_save", "data": "[web]\nport = 9999\n"}),
        )
        .await;
        let reply = ws_auth_read_until(&mut ws, "config_status").await;
        assert_eq!(
            reply["status"], "error",
            "config_save must be rejected: {reply}"
        );
        assert!(
            reply["msg"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "rejection must say why: {reply}"
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("re-read temp config"),
            config_before,
            "rejected config_save must not touch the file"
        );

        // manifest_save (negative only — see the header comment)
        let manifest_before = std::fs::read_to_string("system_manifest.md").unwrap_or_default();
        ws_auth_send(&mut ws, json!({"type": "manifest_save", "data": "# probe"})).await;
        let reply = ws_auth_read_until(&mut ws, "manifest_status").await;
        assert_eq!(
            reply["status"], "error",
            "manifest_save must be rejected: {reply}"
        );
        assert!(
            reply["msg"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "rejection must say why: {reply}"
        );
        assert_eq!(
            std::fs::read_to_string("system_manifest.md").unwrap_or_default(),
            manifest_before,
            "rejected manifest_save must not touch the file"
        );

        // slash_cmd — the sharp one. /status is read-only, so it is safe to
        // run authenticated later; unauthenticated it must never reach the
        // dispatcher (which can /support send). The bus bridge re-wraps the
        // reply, so the text lands in "data", not "msg".
        ws_auth_send(&mut ws, json!({"type": "slash_cmd", "cmd": "/status"})).await;
        let reply = ws_auth_read_until(&mut ws, "ollama_response").await;
        assert!(
            reply["data"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "slash_cmd must be rejected: {reply}"
        );

        // WHEN the client authenticates,
        // THEN the same calls work.
        ws_auth_send(&mut ws, json!({"type": "auth", "token": WS_AUTH_TOKEN})).await;
        let reply = ws_auth_read_until(&mut ws, "auth_status").await;
        assert_eq!(reply["status"], "ok", "auth must succeed: {reply}");

        // routine_toggle now works
        ws_auth_send(
            &mut ws,
            json!({"type": "routine_toggle", "id": seed_id, "enabled": !seed_enabled}),
        )
        .await;
        let reply = ws_auth_read_until(&mut ws, "routine_status").await;
        assert_eq!(reply["ok"], true, "authed toggle must work: {reply}");
        assert_eq!(reply["enabled"], !seed_enabled, "toggle must flip: {reply}");
        assert_eq!(
            routines
                .read()
                .await
                .list()
                .iter()
                .find(|r| r.id == seed_id)
                .expect("seed routine still present")
                .enabled,
            !seed_enabled,
            "authed toggle must change state"
        );

        // routine_create now works
        ws_auth_send(
            &mut ws,
            json!({"type": "routine_create", "name": "ws-auth-probe", "schedule": "daily 03:00", "agent_role": "", "task": "probe", "backend": "auto", "enabled": true}),
        )
        .await;
        let reply = ws_auth_read_until(&mut ws, "routine_saved").await;
        assert_eq!(reply["ok"], true, "authed create must work: {reply}");
        let probe_id = reply["id"].as_str().expect("created id").to_string();
        assert!(!probe_id.is_empty(), "created routine needs an id: {reply}");
        assert!(
            routines
                .read()
                .await
                .list()
                .iter()
                .any(|r| r.id == probe_id),
            "authed create must add the routine"
        );

        // routine_update now works
        ws_auth_send(
            &mut ws,
            json!({"type": "routine_update", "id": probe_id, "name": "ws-auth-probe-renamed"}),
        )
        .await;
        let reply = ws_auth_read_until(&mut ws, "routine_saved").await;
        assert_eq!(reply["ok"], true, "authed update must work: {reply}");
        assert_eq!(
            routines
                .read()
                .await
                .list()
                .iter()
                .find(|r| r.id == probe_id)
                .expect("probe routine present")
                .name,
            "ws-auth-probe-renamed",
            "authed update must change state"
        );

        // routine_delete now works
        ws_auth_send(&mut ws, json!({"type": "routine_delete", "id": probe_id})).await;
        let reply = ws_auth_read_until(&mut ws, "routine_status").await;
        assert_eq!(reply["ok"], true, "authed delete must work: {reply}");
        assert!(
            routines
                .read()
                .await
                .list()
                .iter()
                .all(|r| r.id != probe_id),
            "authed delete must remove the routine"
        );

        // slash_cmd now works — /status runs, and the reply is a real status
        // dump, not a rejection.
        ws_auth_send(&mut ws, json!({"type": "slash_cmd", "cmd": "/status"})).await;
        let reply = ws_auth_read_until(&mut ws, "ollama_response").await;
        assert!(
            !reply["data"]
                .as_str()
                .unwrap_or("")
                .contains(WS_AUTH_NOT_AUTHED),
            "authed slash_cmd must run: {reply}"
        );

        // Cleanup: close the socket, stop the server, remove temp files.
        // system_manifest.md is handled by the Drop guard above.
        let _ = ws.close(None).await;
        server.abort();
        let _ = std::fs::remove_file(&routines_path);
        let _ = std::fs::remove_file(&config_path);
    }

    // ── WebSocket Origin check (review H1, task 369) ────────────────────────

    #[test]
    fn ws_origin_allowed_cases() {
        fn headers(origin: Option<&str>, host: Option<&str>) -> HeaderMap {
            let mut h = HeaderMap::new();
            if let Some(o) = origin {
                h.insert(header::ORIGIN, o.parse().unwrap());
            }
            if let Some(host) = host {
                h.insert(header::HOST, host.parse().unwrap());
            }
            h
        }
        // No Origin (non-browser client): allowed.
        assert!(ws_origin_allowed(&headers(None, Some("127.0.0.1:8443"))));
        // Same-origin: allowed (explicit ports, default ports,
        // case-insensitive host).
        assert!(ws_origin_allowed(&headers(
            Some("http://127.0.0.1:8443"),
            Some("127.0.0.1:8443")
        )));
        assert!(ws_origin_allowed(&headers(
            Some("https://192.168.1.168:8443"),
            Some("192.168.1.168:8443")
        )));
        assert!(ws_origin_allowed(&headers(
            Some("https://example.com"),
            Some("example.com")
        )));
        assert!(ws_origin_allowed(&headers(
            Some("https://EXAMPLE.com:8443"),
            Some("example.com:8443")
        )));
        // Cross-origin: rejected (different host, different port).
        assert!(!ws_origin_allowed(&headers(
            Some("http://evil.example.com"),
            Some("127.0.0.1:8443")
        )));
        assert!(!ws_origin_allowed(&headers(
            Some("http://127.0.0.1:9999"),
            Some("127.0.0.1:8443")
        )));
        // Opaque / malformed: rejected.
        assert!(!ws_origin_allowed(&headers(
            Some("null"),
            Some("127.0.0.1:8443")
        )));
        assert!(!ws_origin_allowed(&headers(
            Some("not a uri :::"),
            Some("127.0.0.1:8443")
        )));
        assert!(!ws_origin_allowed(&headers(
            Some("http://127.0.0.1:8443"),
            None
        )));
    }

    #[tokio::test]
    async fn ws_origin_check_rejects_cross_origin() {
        // GIVEN the server is up on a live socket:
        let _manifest_guard = WsAuthManifestGuard::new();
        let (state, routines_path, config_path) = ws_auth_test_state("origin");
        let app = Router::new()
            .route("/ws", get(ws_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let port = listener.local_addr().expect("listener addr").port();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // WHEN a browser from another origin upgrades,
        // THEN the handshake is rejected (403).
        // ClientRequestBuilder builds the required WS headers from the URI
        // and appends the Origin; a bare Request::builder would miss
        // Sec-WebSocket-Key and fail the handshake client-side.
        let cross = tokio_tungstenite::connect_async(
            tokio_tungstenite::tungstenite::ClientRequestBuilder::new(
                format!("ws://127.0.0.1:{port}/ws").parse().unwrap(),
            )
            .with_header("Origin", "http://evil.example.com"),
        )
        .await;
        assert!(cross.is_err(), "cross-origin WS upgrade must be rejected");

        // WHEN the same origin upgrades, THEN it connects.
        let (mut ws, _) = tokio_tungstenite::connect_async(
            tokio_tungstenite::tungstenite::ClientRequestBuilder::new(
                format!("ws://127.0.0.1:{port}/ws").parse().unwrap(),
            )
            .with_header("Origin", format!("http://127.0.0.1:{port}")),
        )
        .await
        .expect("same-origin WS connect");
        let _ = ws.close(None).await;

        server.abort();
        let _ = std::fs::remove_file(&routines_path);
        let _ = std::fs::remove_file(&config_path);
    }

    #[tokio::test]
    async fn error_view_shows_written_errors() {
        // M17: an error written via log_to_file must be visible in the
        // web UI error view (serve_error_log). The marker is unique per
        // run so a stale line from an earlier run cannot false-pass.
        // NOTE: this appends one line to the real HOME error log
        // (~/.helix/logs/error_log.md) — the sandbox file, not the
        // R630's; the line is clearly marked as a test marker.
        use axum::response::IntoResponse;
        let marker = format!(
            "M17-TEST-MARKER-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        crate::utils::log_to_file(&marker);
        let resp = serve_error_log().await.into_response();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(&marker),
            "error view must show the line log_to_file just wrote; got: {}",
            &text[..text.len().min(300)]
        );
    }
}
