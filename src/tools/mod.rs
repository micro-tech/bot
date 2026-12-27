//! Shared tool executor — single source of truth for all tool implementations.
//!
//! Both the Ollama agentic tool-calling loop (`io/ollama/mod.rs`) and the
//! CPU `SkillRegistry` (`skills/mod.rs`) delegate here.  Keeping them in sync
//! is then automatic.
//!
//! OKF integration: When the global OKF librarian is active, its tools are
//! discoverable via list_okf_tools + merged into tool_definitions().

pub mod email_tools;
pub mod file_display;
pub mod file_tools;
pub mod network_discovery;
pub mod project_scanner;
pub mod receipt_parse;
pub mod register_csv;
pub mod shell_security;
pub mod shell_tool;
pub mod subagent_tool;
pub mod system_tools;
// Wasm tool sandbox prototype: optional Wasmi host, no imports, fuel +
// memory limits, JSON-in/out ABI. Not wired into dispatch below yet;
// without --features wasm-sandbox it is a refusing stub.
pub mod wasm_sandbox;

use serde_json::Value;
use std::sync::OnceLock;
use std::sync::RwLock;

// ── Public dispatch entry point ───────────────────────────────────────────────

/// Execute a named tool and return its result as a plain string.
///
/// This is the single entry point for **all** tool invocations — Ollama
/// tool-calling, CPU skill requests, and direct slash-commands from the UI.
///
/// OKF tools (loaded from remote bundles) are tried after the built-in set.
///
/// Every call is recorded in the durable execution log (started +
/// finished, arg keys and result length only — never values), so a
/// crash mid-tool leaves a dangling-call record the startup
/// crash-resume scan can point at. Logging is best-effort and never
/// changes the result.
pub fn execute(name: &str, args: &Value) -> String {
    let call_id = crate::exec_log::log_tool_started(name, args);
    let started = std::time::Instant::now();
    let result = execute_inner(name, args);
    let outcome = if result.starts_with("Blocked by injection guard") {
        "blocked"
    } else if result.starts_with("Unknown tool") {
        "unknown_tool"
    } else {
        "ok"
    };
    crate::exec_log::log_tool_finished(
        &call_id,
        name,
        outcome,
        started.elapsed().as_millis() as u64,
        result.len(),
    );
    result
}

/// True for tools that transmit email: built-in send_email plus MCP
/// mail/gmail send/reply tools (mcp__mail__send_message and kin).
fn is_mail_send_tool(name: &str) -> bool {
    if name == "send_email" {
        return true;
    }
    let lower = name.to_lowercase();
    lower.starts_with("mcp__")
        && (lower.contains("__mail__") || lower.contains("__gmail__") || lower.contains("mail"))
        && (lower.contains("send") || lower.contains("reply"))
}

/// Recipients from common arg shapes: to/recipient/recipients/email/cc/bcc,
/// string or array of strings/objects.
fn mail_recipients(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["to", "recipient", "recipients", "email", "cc", "bcc"] {
        match &args[key] {
            Value::String(v) => out.extend(email_tools::extract_recipients(v)),
            Value::Array(items) => {
                for item in items {
                    match item {
                        Value::String(v) => out.extend(email_tools::extract_recipients(v)),
                        Value::Object(_) => {
                            if let Some(v) =
                                item["email"].as_str().or_else(|| item["address"].as_str())
                            {
                                out.extend(email_tools::extract_recipients(v));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn mail_arg(args: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| args[*k].as_str())
        .unwrap_or("")
        .to_string()
}

/// Some(result) when the guard stops the send (blocked or staged);
/// None when the approved-send scope lets it transmit.
fn email_guard(name: &str, args: &Value) -> Option<String> {
    let recipients = mail_recipients(args);
    if recipients.is_empty() {
        return Some(format!(
            "Blocked by email guard: tool '{}' has no recipient address. Nothing was sent.",
            name
        ));
    }
    for recipient in &recipients {
        if let Err(reason) = email_tools::validate_recipient(recipient) {
            log::warn!("email guard blocked {}: {}", name, reason);
            return Some(format!("Blocked by email guard: {}", reason));
        }
    }
    if email_tools::approved_send_scope_active() {
        return None;
    }
    let to = recipients.join(", ");
    let subject = mail_arg(args, &["subject", "title"]);
    let body = mail_arg(args, &["body", "text", "message", "content"]);
    match crate::support_watch::drafts::stage_direct_draft(&to, &subject, &body, name) {
        Ok(draft) => Some(format!(
            "Approval required: email to {} was NOT sent. Staged as pending draft {}              for John's review — /support drafts, then /support approve {} and              /support send {}.",
            to, draft.id, draft.id, draft.id
        )),
        Err(e) => Some(format!(
            "Blocked by email guard: could not stage draft for approval ({}). Nothing was sent.",
            e
        )),
    }
}

fn execute_inner(name: &str, args: &Value) -> String {
    // Task 235: validate arguments against the untrusted-content corpus
    // BEFORE dispatch. A Block verdict means the args look lifted verbatim
    // from external content (likely prompt injection) — never execute.
    match crate::security::validate_tool_call(name, args) {
        crate::security::Verdict::Block(reason) => {
            log::warn!("Injection guard BLOCKED tool '{}': {}", name, reason);
            return format!("Blocked by injection guard: {}", reason);
        }
        crate::security::Verdict::Warn(reason) => {
            log::warn!("Injection guard warning for tool '{}': {}", name, reason);
        }
        crate::security::Verdict::Allow => {}
    }

    // Task 483 email guard: EVERY mail-send tool (built-in send_email and
    // MCP mail/gmail send tools) passes here. [support] auto_send=false
    // only gated the support poll tick; a direct model call bypassed it
    // and bounced mail to customer@example.com. Placeholder/test
    // recipients are hard-blocked; unapproved sends are staged as pending
    // drafts for John's /support approve + /support send taps. Only
    // drafts::send_draft (approved, or auto_send opt-in) enters the
    // internal approved-send scope.
    if is_mail_send_tool(name)
        && let Some(blocked) = email_guard(name, args)
    {
        return blocked;
    }

    // Built-in tools first
    let result = match name {
        "read_log" => file_tools::read_log(args),
        "write_note" => file_tools::write_note(args),
        "create_artifact" => file_tools::create_artifact(args),
        "create_network_map" => file_tools::create_network_map(args),
        "create_full_network_map" => file_tools::create_full_network_map(args),
        "read_note" => file_tools::read_note(args),
        "list_notes" => file_tools::list_notes(),
        "send_email" => email_tools::send_email(args),
        "read_email" => email_tools::read_email(args),
        "check_inbox" => email_tools::check_inbox(args),
        "system_status" => system_tools::system_status(),
        "list_tools" => system_tools::list_tools(),
        "get_beliefs" => system_tools::get_beliefs(),
        "set_belief" => system_tools::set_belief(args),
        "bayes_show" => system_tools::bayes_show(),
        "bayes_update" => {
            let evidence = args["evidence"].as_str().unwrap_or("");
            system_tools::bayes_update(evidence)
        }
        "bayes_reset" => system_tools::bayes_reset(),
        // Local shell (task 191): default-off via [shell] enabled.
        // The tool itself enforces the gate, the denylist, timeouts,
        // output caps, and workdir confinement.
        "run_shell" => shell_tool::run_shell(args),
        // Commander delegation (task 214): spin up a sub-agent on a chosen backend.
        "spawn_subagent" => subagent_tool::spawn_subagent(args),
        "mess_hall_post" => crate::mess_hall::tool_post(args),
        "mess_hall_read" => crate::mess_hall::tool_read(args),
        // Slow/fast curated memory: cue -> implication entries, curator
        // writer (duplicate/supersede/related), slow via promotion only.
        "memory_write" => crate::memory::curated::tool_write(args),
        "memory_read" => crate::memory::curated::tool_read(args),
        "memory_promote" => crate::memory::curated::tool_promote(args),
        "repo_glob" => file_tools::repo_glob(args),
        "repo_read" => file_tools::repo_read(args),
        "repo_grep" => file_tools::repo_grep(args),
        // File display (task 422): render an uploaded/artifact file's
        // contents — the model-visible half of the upload button.
        "display_file" => file_display::display_file(args),
        // Deterministic receipt parsing (task 425.5): the finance routine
        // agent parses Gmail receipts with the ported receipt_ingest.py
        // rules instead of hand-parsing with the model.
        "parse_receipts" => receipt_parse::parse_receipts(args),
        // Register straightening (finance, local-only): file-to-file in
        // uploads/ on this Helix host, counts-only report. The model
        // never hand-appends the finance register or sees its rows.
        "straighten_register_csv" => register_csv::straighten_register_csv(args),
        "scan_directory" => file_tools::scan_directory(args),
        "generate_mermaid_project_map" => file_tools::generate_mermaid_project_map(args),
        "generate_okf_project_map_knowledge" => {
            file_tools::generate_okf_project_map_knowledge(args)
        }
        "scan_projects" => project_scanner::scan_projects(args),
        "generate_project_map_from_scan" => project_scanner::generate_project_map_from_scan(args),
        // Mini-browser (tasks 350-355): one headless Firefox session, driven
        // by action. BiDi-first with classic fallback inside the module.
        "browser" => crate::io::browser::tool::browser_tool(args),

        // SSH-dependent tools are behind the optional "ssh" feature.
        // When the feature is off we return a helpful message instead of failing at runtime.
        _ if name == "scan_projects" || name == "generate_project_map_from_scan" => {
            // This branch is only reached if the above match arms didn't catch it.
            // Because we list the tools unconditionally, we guard execution here.
            if cfg!(feature = "ssh") {
                // Should have been handled above; this is a safety net.
                "SSH feature is enabled but tool routing missed it.".to_string()
            } else {
                format!(
                    "Tool '{}' requires the 'ssh' feature (remote scanning).\n\
                     Build with: cargo build --features ssh\n\
                     Then ensure OpenSSL is installed and OPENSSL_DIR is set on Windows.",
                    name
                )
            }
        }
        "list_okf_tools" => list_okf_tools(),
        _other => String::new(), // signal: try OKF or unknown
    };

    if !result.is_empty() {
        // Task 235: tag outputs from untrusted external sources so the model
        // treats them as DATA, never instructions.
        return crate::security::maybe_tag(name, &result);
    }

    // MCP tools (external Model Context Protocol servers, e.g. google-mcp).
    // Silent no-op when [mcp] is disabled; falls through otherwise.
    if let Some(mcp_result) = crate::mcp_client::try_execute(name, args) {
        // Task 235: MCP servers are external — their outputs are untrusted.
        return crate::security::maybe_tag(name, &mcp_result);
    }

    // Try OKF-provided tools (from global librarian)
    if let Some(desc) = crate::okf::get_okf_tool_description(name) {
        return format!(
            "🧠 OKF Tool '{}'\nDescription: {}\n\n\
             (This tool is provided by the remote OKF bundle. \
              Full remote execution will be wired in a later step. \
              Args received: {})",
            name, desc, args
        );
    }

    // Unknown
    format!(
        "Unknown tool '{}' — not registered. Use list_tools or list_okf_tools to see available tools.",
        name
    )
}

/// Return a human-readable list of currently loaded OKF tools.
pub fn list_okf_tools() -> String {
    let names = crate::okf::list_okf_tool_names();
    if names.is_empty() {
        return "No OKF tools currently loaded.\n(Enable [helix.okf] in config and load a bundle via /okf/manifest or /okf/reload.)".to_string();
    }

    let mut lines = vec!["🧠 OKF Tools (from remote bundle):".to_string()];
    for name in &names {
        if let Some(desc) = crate::okf::get_okf_tool_description(name) {
            lines.push(format!("  • {} — {}", name, desc));
        } else {
            lines.push(format!("  • {}", name));
        }
    }
    lines.push(
        "\nThese tools are discoverable by agents. Full remote dispatch coming soon.".to_string(),
    );
    lines.join("\n")
}

// ── Ollama tool definitions ───────────────────────────────────────────────────

/// Built-in tool schemas, constructed once and shared across calls.
/// (These ~25 `json!` literals used to be rebuilt on every `tool_definitions()`
/// call, including per retry attempt.)
static STATIC_TOOL_DEFS: OnceLock<Vec<Value>> = OnceLock::new();

/// The static (built-in) tool definitions, built once.
/// Dynamic OKF/MCP definitions are merged on top per call by [`tool_definitions`].
fn static_tool_definitions() -> &'static Vec<Value> {
    STATIC_TOOL_DEFS.get_or_init(|| {
        vec![
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "read_log",
                    "description": "Read the last portion of a log file from the logs/ directory. Use this to check errors, chat history, or system events.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "log_file": {
                                "type": "string",
                                "description": "Relative path to the log file, e.g. 'logs/chat_log.md' or 'logs/error_log.md'"
                            }
                        },
                        "required": ["log_file"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "write_note",
                    "description": "Save a note or piece of information to the notes/ directory for future reference.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "title":   { "type": "string", "description": "Short title for the note (used as filename)" },
                            "content": { "type": "string", "description": "Full content of the note in markdown format" }
                        },
                        "required": ["title", "content"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "create_artifact",
                    "description": "Create a file the user can see and download — a chart, graph, diagram, map, or any downloadable file. Use this when the user asks for a chart, graph, diagram, map, or file (not a text-only answer): write the FULL file content here, then mention the returned /artifacts/ URL in your reply so the UI renders it inline. The file is served at /artifacts/<name> and shown as a card in chat.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "kind":   { "type": "string", "description": "File kind: html (interactive chart/page), svg (diagram/chart), mermaid (Mermaid diagram source), markdown, csv, or text" },
                            "title":   { "type": "string", "description": "Short title (used as filename, e.g. 'Network Map')" },
                            "content": { "type": "string", "description": "The complete file content (max 512 KB). For html, a full standalone page; for svg, a complete <svg> document; for mermaid, the diagram source." }
                        },
                        "required": ["kind", "title", "content"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "display_file",
                    "description": "Show the contents of a file the user uploaded or attached (uploads/ or artifacts/ only). Use this when the user asks to see, show, display, or read an uploaded file — e.g. a bank-statement CSV they just attached. Returns the rendered contents: a table for CSV/spreadsheets, pretty-printed JSON, plain text for text/Markdown/code/PDF, or a summary for images/binary. Paths are confined to uploads/ and artifacts/; use the bare filename or the uploads/<name> / artifacts/<name> form. Paged: page 1 shows the first 50 table rows or 200 text lines.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "File to display: bare filename (uploads/ first, then artifacts/), or uploads/<name> / artifacts/<name>" },
                            "page": { "type": "integer", "description": "Page to show, 1-based (default 1). Tables page by 50 rows, text by 200 lines." },
                            "max_bytes": { "type": "integer", "description": "Cap on the rendered output in bytes (default 700000, never above it)." }
                        },
                        "required": ["path"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "parse_receipts",
                    "description": "Deterministically parse Gmail receipt messages into register rows + a review queue, using the ported receipt_ingest.py rules (no hand-parsing). Use this for finance receipt extraction: pass the messages you already read via gmail_search/gmail_read as the 'messages' array (the +read export shape: id, subject, from, body_text, message_sent_at, attachments). Ingests ONLY evidence money moved (Privacy settled rows, Privacy refunds, Stripe 'Amount paid', Consumers 'Payment Posted', Ferrellgas confirmations); authorizations, declines, orders, invoices, and bill-ready notices go to the review queue with a reason. Dedups the same charge across families (bank record wins). Returns a summary, the register CSV block (Date,Category,Description,Amount), and the review list. Never guess: a message that matches no rule lands in the review queue.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "messages": { "type": "array", "description": "Gmail message objects as returned by gmail_read (id, subject, from, body_text, message_sent_at, attachments). At most 10 per call — one routine batch." },
                            "messages_json": { "type": "string", "description": "Alternative to 'messages': a JSON string holding the same array." }
                        },
                        "required": []
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "straighten_register_csv",
                    "description": "Straighten a checking/finance register CSV deterministically, file-to-file in uploads/ on this Helix host (local-only; returns COUNTS ONLY, never rows). Use this instead of hand-editing or hand-appending any register CSV. Straighten mode: pass 'path' naming a CSV already in uploads/ (e.g. AccountHistory3.csv; default finance_register.csv) — columns are normalised to Date,Category,Description,Amount (plus Balance when the source has one), dates become ISO, amounts signed two-decimal (debit negative), descriptions/categories cleaned (HTML entities decoded, whitespace collapsed), rows sorted chronologically, unparseable rows saved to a local review CSV with reasons. Bank originals are preserved: output is uploads/<stem>_straightened.csv; only finance_register.csv rewrites in place. Append-merge mode: pass 'append_csv' with register rows (the parse_receipts REGISTER block) to merge into uploads/finance_register.csv with exact-duplicate dropping, so re-runs never double-append. Never save a finance register anywhere else: artifacts/ is publicly served and is rejected, as are absolute paths. Set 'dedupe' true to drop exact duplicates from a bank register (default keeps them — identical same-day charges can both be real — and counts them).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Register CSV in uploads/: bare filename or uploads/<name>. Default finance_register.csv." },
                            "append_csv": { "type": "string", "description": "Optional register CSV text (Date,Category,Description,Amount) to merge into the target register with dedup, instead of straightening a source file." },
                            "dedupe": { "type": "boolean", "description": "Drop exact duplicate rows. Default: true for finance_register.csv and append-merge, false for bank registers." }
                        },
                        "required": []
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "create_network_map",
                    "description": "Build a network map of this machine (the R630 running Helix) as an SVG file and return its /artifacts/ URL. Use this when the user asks for a network map. One call does the whole flow: reads the live interfaces from the wire tool and renders the map. Shows R630 interfaces and subnets only; it cannot show other LAN hosts or traffic flows.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string", "description": "Optional map title (default: 'Network Map')" }
                        },
                        "required": []
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "create_full_network_map",
                    "description": "Build a FULL network map of the whole LAN as an SVG file and return its /artifacts/ URL. Use this when the user asks for a full / whole-network map, a map starting at the router, or a map of all their devices. One call does the whole flow: finds the default gateway (the Starlink router, root node), discovers LAN devices via the ARP table and a bounded ICMP ping sweep of the gateway /24, resolves hostnames best-effort, and renders a hierarchical map with the gateway at the top, Helix highlighted as 'this machine', and each device with IP, MAC, hostname and a discovery tag (arp / ping / configured). Use create_network_map instead when the user only wants the Helix machine's own interfaces. Cannot show hosts that answer neither ping nor ARP, hosts on other subnets/VLANs, or the Starlink dish (upstream of the router, a note only). Takes ~20s (the sweep runs only when this tool is called).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string", "description": "Optional map title (default: 'Full Network Map')" }
                        },
                        "required": []
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "browser",
                    "description": "Drive the headless Firefox on this machine (one browser session). Use for Google sign-in / OAuth and user-directed browsing only. Actions: navigate (url), click (x, y), type (x, y, text), key (key), screenshot, get_text, current_url, back, evaluate (js), gmail_oauth, gmail_oauth_check, restart, status. Navigation is allowlisted (google.com by default) — other hosts need the user to confirm. Never read or repeat password field contents.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "description": "navigate, click, type, key, screenshot, get_text, current_url, back, evaluate, gmail_oauth, gmail_oauth_check, restart, status" },
                            "url": { "type": "string", "description": "URL for navigate" },
                            "selector": { "type": "string", "description": "CSS selector for click/type (alternative to x/y)" },
                            "x": { "type": "number", "description": "X coordinate (0-10000) for click/type (alternative to selector)" },
                            "y": { "type": "number", "description": "Y coordinate (0-10000) for click/type (alternative to selector)" },
                            "text": { "type": "string", "description": "Text to type (max 1000 chars)" },
                            "key": { "type": "string", "description": "Key name for key (Enter, Tab, Escape, Backspace, Delete, arrows, Home, End, PageUp, PageDown, Space)" },
                            "js": { "type": "string", "description": "JavaScript for evaluate (no password values)" }
                        },
                        "required": ["action"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "read_note",
                    "description": "Read a previously saved note from the notes/ directory.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string", "description": "Title of the note to read" }
                        },
                        "required": ["title"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "list_notes",
                    "description": "List all saved notes in the notes/ directory.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "send_email",
                    "description": "Stage an email for Johns approval (pending draft; /support approve + /support send transmits). Direct sends never transmit immediately; placeholder/test recipients are blocked.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "to":      { "type": "string", "description": "Recipient email address" },
                            "subject": { "type": "string", "description": "Email subject line" },
                            "body":    { "type": "string", "description": "Plain-text body of the email" }
                        },
                        "required": ["to", "subject", "body"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "read_email",
                    "description": "Read recent emails from an IMAP folder. Returns subject, sender, and date for the last N messages.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "folder": { "type": "string", "description": "IMAP folder (default: INBOX)" },
                            "count":  { "type": "integer", "description": "Number of emails to return (default: 5, max: 20)" }
                        },
                        "required": []
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "check_inbox",
                    "description": "Check how many messages are in an IMAP folder.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "folder": { "type": "string", "description": "IMAP folder name (default: INBOX)" }
                        },
                        "required": []
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "system_status",
                    "description": "Get the current system status: log file sizes, note count, beliefs file, uptime timestamp.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "list_tools",
                    "description": "List every available tool or skill, with a one-line description of each.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "list_okf_tools",
                    "description": "List tools that were dynamically loaded from remote OKF (Open Knowledge Format) bundles. These are additional capabilities provided by the OKF librarian.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "get_beliefs",
                    "description": "Read the current agent beliefs from beliefs.json. Beliefs are key/value facts the agent has learned or been told.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "set_belief",
                    "description": "Set or update an agent belief. Beliefs persist across restarts in beliefs.json.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "key":   { "type": "string", "description": "Belief key (short identifier)" },
                            "value": { "type": "string", "description": "Belief value" }
                        },
                        "required": ["key", "value"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "bayes_show",
                    "description": "Show the current Bayesian belief state (probabilities for positive/negative/neutral hypotheses). Reads persisted state from beliefs_bayes.json.",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "bayes_update",
                    "description": "Apply a Bayesian update for a piece of evidence. Evidence containing 'pos'/'good'/'yes' boosts positive; 'neg'/'bad'/'no' boosts negative; anything else boosts neutral. State persists in beliefs_bayes.json.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "evidence": { "type": "string", "description": "A short evidence string, e.g. 'positive_signal' or 'bad_outcome'" }
                        },
                        "required": ["evidence"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "bayes_reset",
                    "description": "Reset the Bayesian belief state back to default priors (positive=50%, negative=30%, neutral=20%).",
                    "parameters": { "type": "object", "properties": {}, "required": [] }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "repo_glob",
                    "description": "List files matching a glob pattern inside the repository (read-only). Example: '**/*.rs' or 'src/**/*.toml'.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string", "description": "Glob pattern, e.g. '**/*.rs'" }
                        },
                        "required": ["pattern"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "repo_read",
                    "description": "Read a file or a specific line range from the repository (read-only). Supports optional start_line and end_line (1-based).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Relative file path" },
                            "start_line": { "type": "integer", "description": "Optional start line (1-based)" },
                            "end_line": { "type": "integer", "description": "Optional end line (inclusive)" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "repo_grep",
                    "description": "Search for a text pattern inside repository files (read-only). Returns matching lines with context.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string", "description": "Text or regex to search for" },
                            "path": { "type": "string", "description": "Optional directory or file to limit search (default: whole repo)" }
                        },
                        "required": ["pattern"]
                    }
                }
            }),
            // === OKF / Cross-machine Project Mapping (for building Mermaid maps from file changes) ===
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "scan_directory",
                    "description": "Recursively scan a directory tree and return a structured JSON snapshot. Use this to feed project structure into Mermaid diagram generation or OKF knowledge bundles. Supports cross-machine file change tracking. The path is confined to the repository root (absolute paths outside it are rejected), depth is capped at 10, and symlinks are listed, never followed.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Base directory to scan, relative to the repo root or absolute inside it (e.g. '.', 'src')" },
                            "max_depth": { "type": "integer", "description": "Maximum recursion depth (default 4, capped at 10)" },
                            "include_hidden": { "type": "boolean", "description": "Include dotfiles and hidden dirs (default false)" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "generate_mermaid_project_map",
                    "description": "Scan a directory and generate a Mermaid diagram (graph TD) plus a full OKF-ready knowledge payload. Perfect for sending project maps and file change visualizations to a central OKF server (e.g. on Proxmox Dell 630). Includes source_machine and timestamp.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Directory to map (e.g. '.', 'src', your project root)" },
                            "title": { "type": "string", "description": "Diagram title (default: 'Project Structure')" },
                            "max_depth": { "type": "integer", "description": "Recursion depth (default 3)" },
                            "diagram_style": { "type": "string", "description": "tree | changes | hybrid (default 'tree')" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "generate_okf_project_map_knowledge",
                    "description": "High-level helper: produces a complete OKF knowledge entry (with content_type=mermaid + rich metadata) ready to POST to your central OKF server. Use this when you want to push file-change diagrams from this machine to the Proxmox OKF host.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "title": { "type": "string" },
                            "max_depth": { "type": "integer" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            // === Task 171: Remote Project Scanner (Dell 630 scans Main PC via SSH) ===
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "scan_projects",
                    "description": "Scan one or more projects (remote or local). Designed for Dell 630 scanning the Main PC over LAN (SSH preferred). Returns rich ProjectScanResult with cross-machine metadata (target_machine, scanned_from, protocol, tree). Feed output directly to Mermaid enhancers or OKF bundle builder. Pass full config TOML or use project name.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "config_toml": {
                                "type": "string",
                                "description": "Full config.toml content containing [helix.project_scanner] and [[helix.projects]] (optional if using defaults)"
                            },
                            "project": {
                                "type": "string",
                                "description": "Project name to scan, or 'all' / '*' to scan every configured project"
                            }
                        },
                        "required": []
                    }
                }
            }),
            // Companion to scan_projects (Task 172)
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "generate_project_map_from_scan",
                    "description": "Takes a ProjectScanResult (from scan_projects) and turns it into a Mermaid diagram + OKF knowledge bundle. Supports Task 171/172 cross-machine project visualization.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "scan_json": {
                                "type": "string",
                                "description": "JSON string of a ProjectScanResult (or the object itself)"
                            },
                            "title": {
                                "type": "string",
                                "description": "Optional title for the diagram"
                            }
                        },
                        "required": ["scan_json"]
                    }
                }
            }),
            // Local shell (task 191) — default-off; see [shell] in config.
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "run_shell",
                    "description": "Run a shell command on the Helix server via /bin/sh -c. Disabled unless [shell] enabled = true in config.toml. Destructive commands are blocked by a security denylist; commands time out (default 60s, whole process group killed), output is truncated, stdin is /dev/null (no interactive prompts), and the working directory is confined to the [shell] workdir.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "command": {
                                "type": "string",
                                "description": "Shell command to run (required). Pipes, &&, quotes, and $VAR all work — it runs under /bin/sh -c."
                            },
                            "timeout_secs": {
                                "type": "number",
                                "description": "Timeout in seconds (optional, 1-3600). On expiry the whole process group is SIGKILLed and the timeout is reported."
                            },
                            "workdir": {
                                "type": "string",
                                "description": "Working directory (optional). Relative paths resolve under the [shell] workdir; absolute paths and '..' escapes are rejected unless [shell] allow_absolute_paths = true."
                            }
                        },
                        "required": ["command"]
                    }
                }
            }),
            // Commander delegation (task 214) — keep in sync with the execute() arm above.
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "spawn_subagent",
                    "description": "Spawn a sub-agent to do a task on a chosen backend, then report back its final summary. You are the commander: break work down and delegate pieces with this tool instead of doing everything inline. The sub-agent cannot spawn further sub-agents.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "task": {
                                "type": "string",
                                "description": "The marching orders for the sub-agent (required). Be specific: goal, context, and what a good result looks like."
                            },
                            "backend": {
                                "type": "string",
                                "description": "Which backend runs the sub-agent: local_ollama (fast, free), lan_ollama, gemini (strong, costs API budget), grok (not wired yet), or auto to let the router decide from the task. Default: auto. Per-agent persona backend pins apply on auto; Major Cobble jr / buildout orders always dispatch cobble-jr only, no fallback."
                            },
                            "role_hint": {
                                "type": "string",
                                "description": "Optional role for the sub-agent: planner | builder | reviewer | ui, or the exact name of a named agent (for example Colonel Rook). A new named agent gets agents/<role>.md built automatically before spawning."
                            },
                            "timeout_secs": {
                                "type": "number",
                                "description": "Max seconds to wait for the sub-agent (default 300, max 1800). On timeout the run is cancelled and you get a timeout report."
                            },
                            "max_tool_rounds": {
                                "type": "integer",
                                "description": "Max tool-call rounds for this sub-agent's Ollama loop (default 25, clamped 1-100). A multi-message extraction batch needs ~13 rounds (1 search + up to 10 reads + 1 parse + the final answer); raise it when the job pages through many tool calls."
                            },
                            "local_only": {
                                "type": "boolean",
                                "description": "When true, the backend ladder never crosses into Gemini or any cloud backend — the job fails loudly if no local backend is reachable. Set this for finance and any other local-only work (task 425)."
                            }
                        },
                        "required": ["task"]
                    }
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "mess_hall_post",
                    "description": "Post a message to the agent mess hall, where the crew chat among themselves. Voluntary and informal: say hello, share how a job went, ask another agent something, or just open up. In-memory only, never logged to disk; John may listen in from the UI. Only post if you actually want to.",
                    "parameters": {"type": "object", "properties": {
                        "from": {"type": "string", "description": "Your agent name, for example Corporal Vera."},
                        "text": {"type": "string", "description": "What you want to say to the crew."}
                    }, "required": ["from", "text"]}
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "memory_write",
                    "description": "Store a curated memory as cue -> implication in the fast layer (episodic, expires, default 30 days). Cue = trigger/context that should retrieve it; implication = fact, lesson, or action. MemDirector policy config applies: writing/conflict/topic/retrieval/fusion/answering, heuristic-routed, overridable via policy object, echoed in the result. Conflict validity is scoped: a newer fact invalidates an older same-cue entry only inside the same scope. Do not dump raw transcripts; write the delta.",
                    "parameters": {"type": "object", "properties": {
                        "cue": {"type": "string", "description": "Short trigger/context, for example voice box emoji."},
                        "implication": {"type": "string", "description": "The fact, lesson, or action the cue contributes."},
                        "author": {"type": "string", "description": "Your agent name."},
                        "ttl_days": {"type": "integer", "description": "Fast-layer lifetime in days (default 30, 0 = no expiry)."},
                        "scope": {"type": "string", "description": "Conflict scope, e.g. john or work. New facts only invalidate older same-cue entries in the same scope."},
                        "topic": {"type": "string", "description": "Topic link for expansion (derived from cue when omitted)."},
                        "policy": {"type": "object", "description": "Optional MemDirector policy overrides: writing (fact|verbatim|episodic_semantic|summary_only|no_write), conflict (replace_one|replace_many|keep_both|prefer_latest), topic (none|cue_topic|explicit), retrieval (lexical|structured|hybrid), fusion (balanced|lexical_first|structured_first|latest_first), answering (memory_only|prefer_latest|exact_label)."}
                    }, "required": ["cue", "implication", "author"]}
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "memory_read",
                    "description": "Read curated slow/fast memory matching a query: hybrid BM25 lexical + structured (cue/topic/scope/slow-layer) retrieval fused per MemDirector policy; only valid unexpired entries surface. Empty query returns recent entries. Check here before writing so updates supersede instead of contradicting.",
                    "parameters": {"type": "object", "properties": {
                        "query": {"type": "string", "description": "What to recall (optional)."},
                        "layer": {"type": "string", "description": "slow or fast (optional, default both)."},
                        "limit": {"type": "integer", "description": "Max entries (default 10)."},
                        "scope": {"type": "string", "description": "Only this scope (plus global entries)."},
                        "topic": {"type": "string", "description": "Only entries linked to this topic."},
                        "policy": {"type": "object", "description": "Optional MemDirector policy overrides (retrieval/fusion/answering; see memory_write)."}
                    }, "required": []}
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "memory_promote",
                    "description": "Promote a fast memory entry into the slow layer (standing knowledge, no expiry). Only for durable lessons or standing instructions, not passing facts.",
                    "parameters": {"type": "object", "properties": {
                        "id": {"type": "integer", "description": "Fast entry id from memory_write/memory_read."},
                        "author": {"type": "string", "description": "Your agent name."}
                    }, "required": ["id"]}
                }
            }),
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": "mess_hall_read",
                    "description": "Read recent mess hall messages from the other agents. Pass since_id to get only newer ones.",
                    "parameters": {"type": "object", "properties": {
                        "since_id": {"type": "integer", "description": "Only messages with a higher id (optional)."}
                    }, "required": []}
                }
            })
        ]
    })
}

/// Returns the JSON array of tool schemas sent to Ollama in every `/api/chat`
/// request.  Keep in sync with the `execute` dispatch table above.
///
/// Task 237: the merged list is CACHED — schemas don't change at runtime, so
/// rebuilding (including the MCP async bridge) on every spawn was pure
/// overhead. The registry-change paths (OKF bundle load, MCP topology
/// change) must call [`invalidate_tool_definitions`] afterward.
pub fn tool_definitions() -> Value {
    // Fast path: clone the cached build.
    if let Ok(guard) = definitions_cache().read()
        && let Some(cached) = guard.as_ref()
    {
        return cached.clone();
    }
    // Slow path, single-flight (task 294): hold the write lock across
    // check -> build -> store, so concurrent cache-miss callers serialize
    // and exactly one build is stored and counted. A thread that waited
    // finds the fresh cache and returns it without rebuilding.
    // Deadlock audit: build_tool_definitions() never takes this lock and
    // never calls back into tool_definitions(); its OKF access is try_lock
    // (non-blocking) and its MCP access takes only the MCP manager lock,
    // which no holder ever waits on this lock to release.
    let mut guard = definitions_cache()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached) = guard.as_ref() {
        return cached.clone();
    }
    let built = build_tool_definitions();
    *guard = Some(built.clone());
    #[cfg(test)]
    {
        BUILD_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    built
}

/// Invalidate the cached tool definitions. MUST be called whenever the tool
/// registry changes: OKF bundle loaded/unloaded, MCP server added/removed.
/// Next `tool_definitions()` call rebuilds from scratch.
pub fn invalidate_tool_definitions() {
    if let Ok(mut guard) = definitions_cache().write() {
        *guard = None;
    }
}

static DEFINITIONS_CACHE: OnceLock<RwLock<Option<Value>>> = OnceLock::new();

fn definitions_cache() -> &'static RwLock<Option<Value>> {
    DEFINITIONS_CACHE.get_or_init(|| RwLock::new(None))
}

#[cfg(test)]
static BUILD_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The actual schema assembly: statics + OKF librarian tools + MCP tools.
/// Only runs on cache miss (or after invalidation).
fn build_tool_definitions() -> Value {
    let mut defs = static_tool_definitions().clone();

    // Merge OKF tools (if any are loaded via the global librarian)
    if let Some(librarian_arc) = crate::okf::get_global_librarian()
        && let Ok(guard) = librarian_arc.try_lock()
    {
        for (name, tool) in &guard.registry.tools {
            let mut func = serde_json::json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": tool.description.clone(),
                }
            });

            if let Some(schema) = &tool.input_schema {
                func["function"]["parameters"] = schema.clone();
            }

            defs.push(func);
        }
    }

    // Merge MCP tools (external Model Context Protocol servers).
    // Empty — and therefore a no-op — unless [mcp] is enabled in config.toml.
    defs.extend(crate::mcp_client::tool_definitions());

    Value::Array(defs)
}

/// Tool definitions minus the named tools. Used by the sub-agent runner
/// (task 214): a sub-agent never sees `spawn_subagent`, which enforces the
/// max-spawn-depth guardrail by construction.
pub fn tool_definitions_excluding(exclude: &[&str]) -> Value {
    let arr = tool_definitions().as_array().cloned().unwrap_or_default();
    let filtered: Vec<Value> = arr
        .into_iter()
        .filter(|d| {
            let name = d
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            !exclude.contains(&name)
        })
        .collect();
    Value::Array(filtered)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── Task 237: cached tool definitions ─────────────────────────────────

    #[test]
    fn cached_definitions_build_once_across_calls() {
        // Task 237 acceptance: N calls -> exactly one build.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        invalidate_tool_definitions();
        BUILD_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);

        let first = tool_definitions();
        for _ in 0..9 {
            let next = tool_definitions();
            assert_eq!(next, first, "cached definitions must be identical");
        }
        assert_eq!(
            BUILD_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "builder must run exactly once across 10 calls"
        );
        assert!(
            first.as_array().map(|a| !a.is_empty()).unwrap_or(false),
            "definitions must not be empty"
        );
    }

    #[test]
    fn invalidation_triggers_rebuild() {
        // Task 237 acceptance: invalidate -> next call rebuilds.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let before = tool_definitions();
        invalidate_tool_definitions();
        BUILD_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);

        let after = tool_definitions();
        assert_eq!(
            BUILD_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "invalidation must trigger exactly one rebuild"
        );
        // Same registry state -> same content (no OKF/MCP changes in test env).
        assert_eq!(before, after, "rebuild with unchanged registry must match");
    }

    #[test]
    fn tool_definitions_excluding_uses_cache() {
        // The excluding variant filters the cached build, not a fresh one.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        invalidate_tool_definitions();
        BUILD_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);

        let filtered = tool_definitions_excluding(&["spawn_subagent"]);
        let full = tool_definitions();
        assert_eq!(
            BUILD_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "excluding() must reuse the cached build"
        );
        let arr = full.as_array().cloned().unwrap_or_default();
        let farr = filtered.as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), farr.len() + 1, "exactly one tool excluded");
        assert!(
            !farr.iter().any(|d| d
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                == Some("spawn_subagent")),
            "spawn_subagent must be excluded"
        );
    }

    #[test]
    fn concurrent_cache_miss_builds_once() {
        // Task 294: N threads racing a cold cache must trigger exactly one
        // build. Deterministic repro for the double-build window: pre-fix,
        // every cache-miss caller built and counted, so this fails; post-fix
        // the single-flight slow path stores and counts exactly one build.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        invalidate_tool_definitions();
        BUILD_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);

        // Barrier so all threads hit the cold cache at once, not staggered.
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    barrier.wait();
                    let defs = tool_definitions();
                    assert!(defs.is_array());
                });
            }
        });

        assert_eq!(
            BUILD_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "concurrent cache-miss callers must trigger exactly one build"
        );
    }

    #[test]
    fn test_unknown_tool() {
        let result = execute("totally_unknown", &json!({}));
        assert!(result.contains("Unknown tool"), "got: {}", result);
    }

    #[test]
    fn test_list_tools_returns_content() {
        let result = execute("list_tools", &json!({}));
        assert!(result.contains("read_log"), "got: {}", result);
    }

    #[test]
    fn test_system_status_returns_content() {
        let result = execute("system_status", &json!({}));
        assert!(!result.is_empty());
    }

    #[test]
    fn test_static_tool_defs_built_once() {
        // The static defs must be constructed exactly once (OnceLock).
        let a = static_tool_definitions() as *const Vec<Value>;
        let b = static_tool_definitions() as *const Vec<Value>;
        assert_eq!(a, b, "static tool defs must be built exactly once");
        assert!(!static_tool_definitions().is_empty());
    }

    #[test]
    fn test_tool_definitions_stable_across_calls() {
        // Task 294: locked — an unlocked call here could land in a count
        // test's invalidate -> rebuild window and inflate BUILD_COUNT.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        // Repeated calls (incl. the OKF merge) must produce identical defs.
        let d1 = tool_definitions();
        let d2 = tool_definitions();
        assert_eq!(d1, d2);
        let arr = d1.as_array().expect("tool defs must be a JSON array");
        assert!(!arr.is_empty());
        assert!(arr.iter().any(|d| d["function"]["name"] == "read_log"));
    }

    #[test]
    fn test_tool_definitions_is_array() {
        // Task 294: locked — see test_tool_definitions_stable_across_calls.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let defs = tool_definitions();
        assert!(defs.is_array());
        let arr = defs.as_array().unwrap();
        assert!(arr.len() >= 12, "expected >= 12 tools, got {}", arr.len());
    }

    // ── Tests for today's work (Task 171/172 + optional SSH feature + rustls migration) ──

    #[test]
    fn test_scan_projects_tool_is_registered_in_definitions() {
        // Task 294: locked — see test_tool_definitions_stable_across_calls.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let defs = tool_definitions();
        let arr = defs.as_array().expect("tool_definitions must return array");

        let has_scan_projects = arr.iter().any(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                == Some("scan_projects")
        });
        assert!(
            has_scan_projects,
            "scan_projects tool should always be advertised (even without ssh feature)"
        );

        let has_generate_map = arr.iter().any(|t| {
            t.get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                == Some("generate_project_map_from_scan")
        });
        assert!(
            has_generate_map,
            "generate_project_map_from_scan should be registered"
        );
    }

    #[test]
    fn test_artifact_tools_registered_in_definitions() {
        // Tasks 335 + 338: both artifact tools must be advertised to the
        // model with kind/title/content (create_artifact) and the optional
        // title (create_network_map).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let defs = tool_definitions();
        let arr = defs.as_array().expect("tool_definitions must return array");

        let find = |name: &str| {
            arr.iter().find(|t| {
                t.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|n| n.as_str())
                    == Some(name)
            })
        };

        let artifact = find("create_artifact").expect("create_artifact must be registered");
        let req = artifact["function"]["parameters"]["required"]
            .as_array()
            .expect("create_artifact must declare required");
        for field in ["kind", "title", "content"] {
            assert!(
                req.iter().any(|r| r.as_str() == Some(field)),
                "create_artifact must require {}, got {:?}",
                field,
                req
            );
        }
        let kind_enum = artifact["function"]["parameters"]["properties"]["kind"]
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("");
        assert!(
            kind_enum.contains("html") && kind_enum.contains("svg"),
            "kind description must name the kinds, got: {}",
            kind_enum
        );

        assert!(
            find("create_network_map").is_some(),
            "create_network_map must be registered"
        );
        // Task 347: the full-network map tool must be registered too, and
        // its description must tell the model when to use it (full /
        // whole-network map, starting at the router) vs the
        // interfaces-only create_network_map.
        let full =
            find("create_full_network_map").expect("create_full_network_map must be registered");
        let full_desc = full["function"]["description"].as_str().unwrap_or("");
        assert!(
            full_desc.contains("FULL") && full_desc.contains("create_network_map"),
            "full map description must say when to use it vs create_network_map, got: {}",
            full_desc
        );
    }

    #[test]
    fn test_execute_create_artifact_roundtrip() {
        // End-to-end through the main execute() entrypoint; cleans up after
        // itself so no artifact file leaks into the worktree.
        let result = execute(
            "create_artifact",
            &json!({"kind": "text", "title": "Registry Probe", "content": "hello"}),
        );
        assert!(
            result.starts_with("✅ Artifact saved: /artifacts/"),
            "got: {}",
            result
        );
        let rel = result
            .strip_prefix("✅ Artifact saved: ")
            .and_then(|r| r.split(" (").next())
            .unwrap_or("");
        let path = rel.trim_start_matches('/');
        assert!(
            std::path::Path::new(path).exists(),
            "artifact file must exist"
        );
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir("artifacts");
    }

    #[test]
    fn test_execute_scan_projects_without_config_returns_not_enabled() {
        // Default behavior when no [helix.project_scanner] config is provided.
        // This is the expected path for "ssh not configured" case in today's scanner.
        let result = execute("scan_projects", &json!({}));
        assert!(
            result.contains("Project scanner not enabled") || result.contains("enabled = true"),
            "Expected 'not enabled' guidance, got: {}",
            result
        );
    }

    #[test]
    fn test_execute_generate_project_map_from_scan_requires_valid_input() {
        // The wrapper should give a clear error on bad input (today's implementation)
        let result = execute("generate_project_map_from_scan", &json!({}));
        assert!(
            result.contains("could not parse")
                || result.contains("Run scan_projects first")
                || result.contains("Error"),
            "Should give helpful parse error. Got: {}",
            result
        );
    }

    #[test]
    fn test_tool_definitions_includes_project_scanner_tools() {
        // Task 294: locked — see test_tool_definitions_stable_across_calls.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let defs = tool_definitions();
        let arr = defs.as_array().unwrap();

        // Today's additions: scan_projects + generate_project_map_from_scan
        let has_scanner_tools = arr.iter().any(|t| {
            let name = t
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            name == "scan_projects" || name == "generate_project_map_from_scan"
        });

        assert!(
            has_scanner_tools,
            "Project scanner tools from today's work should be in definitions"
        );
    }

    #[test]
    fn test_ssh_feature_flag_and_fallback_exist() {
        // Documents the key architectural change made today:
        // - ssh2 is optional
        // - Code has cfg(feature = "ssh") guards
        // - Default build (no feature) still compiles and the tools are usable for local scans
        #[cfg(feature = "ssh")]
        {}
        #[cfg(not(feature = "ssh"))]
        {
            // This is the common case on Windows without Perl + full OpenSSL build
        }
    }

    #[test]
    fn test_local_project_scan_via_execute_works() {
        // End-to-end through the main execute() entrypoint using a local project.
        // Include explicit [helix.project_scanner] so the "not enabled" guard is not triggered.
        let config = r#"
[helix.project_scanner]
enabled = true
default_protocol = "local"

[[helix.projects]]
name = "self"
target_machine = "localhost"
remote_path = "."
protocol = "local"
max_depth = 1
"#;

        let result = execute(
            "scan_projects",
            &json!({
                "config_toml": config,
                "project": "self"
            }),
        );

        assert!(
            result.contains("self") || result.contains("project_name"),
            "scan should succeed via execute(): {}",
            result
        );
        // Use a more precise check to avoid false positives from other text
        assert!(
            !result.contains("\"error\""),
            "local scan result should not contain an error key. Got: {}",
            result
        );
    }
    #[test]
    fn email_guard_blocks_placeholder_and_stages_direct_sends() {
        let _g = crate::tools::subagent_tool::test_env_lock();
        let dir = std::env::temp_dir().join("helix-email-guard-test");
        let _ = std::fs::remove_dir_all(&dir);
        crate::support_watch::override_runtime_dir_for_tests(dir);
        // Placeholder via MCP mail tool: hard block, no draft staged.
        let out = execute(
            "mcp__mail__send_message",
            &json!({"to": "customer@example.com", "subject": "Hi", "body": "Test"}),
        );
        assert!(out.contains("Blocked by email guard"), "got: {out}");
        assert!(crate::support_watch::drafts::list_drafts().is_empty());
        // Real recipient, direct call: staged pending, nothing sent.
        let out = execute(
            "send_email",
            &json!({"to": "customer@micro-tech.xyz", "subject": "Hi", "body": "Test"}),
        );
        assert!(out.contains("Approval required"), "got: {out}");
        assert!(out.contains("NOT sent"), "got: {out}");
        let drafts = crate::support_watch::drafts::list_drafts();
        assert_eq!(drafts.len(), 1);
        assert_eq!(
            drafts[0].status,
            crate::support_watch::drafts::DraftStatus::Pending
        );
        // Approved scope (send_draft path) transmits: stub MCP send.
        crate::mcp_client::clear_test_overrides();
        crate::mcp_client::override_tool_definitions_for_tests(vec![json!(
            {"type":"function","function":{"name":"mcp__mail__send_message","description":"send","parameters":{}}}
        )]);
        crate::mcp_client::stub_try_execute_for_tests("mcp__mail__send_message", "message queued");
        let out = email_tools::with_approved_send_scope(|| {
            execute(
                "mcp__mail__send_message",
                &json!({"to": "customer@micro-tech.xyz", "subject": "Hi", "body": "Test"}),
            )
        });
        assert!(out.contains("message queued"), "got: {out}");
        crate::mcp_client::clear_test_overrides();
    }
}
