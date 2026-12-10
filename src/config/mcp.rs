use serde::Deserialize;
use std::collections::HashMap;

/// Configuration for the Helix MCP (Model Context Protocol) client.
///
/// This section lets Helix connect to external MCP servers, either spawned
/// as subprocesses over stdio or reached over streamable HTTP, and expose
/// their tools to the agent. Note: this is *not* related to
/// `src/mcp/` ("Master Control Program", the internal bus router).
///
/// ```toml
/// [mcp]
/// enabled = true
///
/// [[mcp.servers]]
/// name = "google"
/// command = "/path/to/google-mcp"
/// args = []
///
/// [mcp.servers.env]
/// GOOGLE_CLIENT_ID = "..."
///
/// # Task 255 (SYSADMIN-01): the support@ watcher adds a second entry once
/// # mail-mcp is installed. One mailbox per process — a second mailbox is a
/// # second [[mcp.servers]] block.
/// # [[mcp.servers]]
/// # name = "mail"
/// # command = "/home/cobble/.local/bin/mail-mcp"
/// # [mcp.servers.env]
/// # MAIL_MCP_... = "..."   # exact var names per the mail-mcp README
/// #
/// # Remote streamable-HTTP server (task 444): set url instead of command.
/// # You.com free web search, no key, 100 queries/day. Queries leave the
/// # machine, so never send finance or private data through it.
/// # [[mcp.servers]]
/// # name = "you"
/// # url = "https://api.you.com/mcp/free"
/// #
/// ```
#[derive(Debug, Clone, Deserialize, Default)]
pub struct McpConfig {
    /// Master switch. When false (the default), the MCP client is a silent
    /// no-op: no servers are spawned and no tools are advertised.
    #[serde(default)]
    pub enabled: bool,

    /// MCP servers to connect to. Each becomes a tool namespace `mcp__<name>__*`.
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

/// How one external MCP server is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransport {
    /// Spawn `command` as a subprocess over stdio.
    Stdio,
    /// Connect to `url` over streamable HTTP.
    Http,
}

/// One external MCP server: either a stdio subprocess (`command`) or a
/// remote streamable-HTTP endpoint (`url`). Exactly one must be set.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct McpServerConfig {
    /// Logical server name. Used in tool namespacing (`mcp__<name>__<tool>`).
    /// Must not contain `__`.
    #[serde(default)]
    pub name: String,

    /// Executable to spawn (absolute path or resolvable via PATH).
    #[serde(default)]
    pub command: String,

    /// Extra argv entries for the server process.
    #[serde(default)]
    pub args: Vec<String>,

    /// Extra environment variables for the server process
    /// (in addition to the inherited environment).
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Streamable-HTTP endpoint URL. Mutually exclusive with `command`.
    #[serde(default)]
    pub url: String,

    /// Extra HTTP headers for a `url` server (e.g. an API key header).
    /// Values are secrets: never logged.
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

impl McpServerConfig {
    /// Selected transport, or None when the entry is unusable: empty or
    /// `__`-containing name, or `command`/`url` not exactly one set.
    pub fn transport(&self) -> Option<McpTransport> {
        if self.name.trim().is_empty() || self.name.contains("__") {
            return None;
        }
        match (!self.command.trim().is_empty(), !self.url.trim().is_empty()) {
            (true, false) => Some(McpTransport::Stdio),
            (false, true) => Some(McpTransport::Http),
            _ => None,
        }
    }

    /// Why this entry is unusable, for a loud log line. Never includes
    /// header or env values.
    pub fn validation_error(&self) -> Option<String> {
        if self.name.trim().is_empty() {
            return Some("mcp: server entry with empty name dropped".into());
        }
        if self.name.contains("__") {
            return Some(format!(
                "mcp: server '{}' dropped: name must not contain '__'",
                self.name
            ));
        }
        match (!self.command.trim().is_empty(), !self.url.trim().is_empty()) {
            (true, true) => Some(format!(
                "mcp: server '{}' dropped: set command or url, not both",
                self.name
            )),
            (false, false) => Some(format!(
                "mcp: server '{}' dropped: set command or url",
                self.name
            )),
            _ => None,
        }
    }
}

impl McpConfig {
    /// Load the top-level `[mcp]` section from a full TOML string.
    /// Missing section (or unparseable input) yields the disabled default.
    /// Fallbacks are logged (task 265) via `config::load_section`.
    pub fn load_from_toml(toml_str: &str) -> Self {
        super::load_section(toml_str, "[mcp]", |v| v.get("mcp").cloned())
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Server entries with a usable name and exactly one of command/url.
    /// Entries whose name contains the `__` namespace separator are dropped
    /// (they would make tool names ambiguous).
    pub fn usable_servers(&self) -> Vec<McpServerConfig> {
        self.servers
            .iter()
            .filter(|s| s.transport().is_some())
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
[helix]
name = "Helix"

[mcp]
enabled = true

[[mcp.servers]]
name = "google"
command = "/opt/helix/bin/google-mcp"
args = ["--verbose"]

[mcp.servers.env]
GOOGLE_CLIENT_ID = "id-123"

[[mcp.servers]]
name = "bare"
command = "my-server"
"#;

    #[test]
    fn parses_enabled_and_servers() {
        let cfg = McpConfig::load_from_toml(FULL);
        assert!(cfg.is_enabled());
        assert_eq!(cfg.servers.len(), 2);

        let google = &cfg.servers[0];
        assert_eq!(google.name, "google");
        assert_eq!(google.command, "/opt/helix/bin/google-mcp");
        assert_eq!(google.args, vec!["--verbose".to_string()]);
        assert_eq!(
            google.env.get("GOOGLE_CLIENT_ID").map(String::as_str),
            Some("id-123")
        );

        // args/env default to empty when omitted
        let bare = &cfg.servers[1];
        assert_eq!(bare.name, "bare");
        assert!(bare.args.is_empty());
        assert!(bare.env.is_empty());
    }

    #[test]
    fn missing_section_is_disabled_by_default() {
        let cfg = McpConfig::load_from_toml("[helix]\nname = \"Helix\"\n");
        assert!(!cfg.is_enabled());
        assert!(cfg.servers.is_empty());
    }

    #[test]
    fn garbage_input_is_disabled_by_default() {
        let cfg = McpConfig::load_from_toml("this is not toml ][[[");
        assert!(!cfg.is_enabled());
    }

    #[test]
    fn usable_servers_filters_bad_entries() {
        let cfg = McpConfig {
            enabled: true,
            servers: vec![
                McpServerConfig {
                    name: "ok".into(),
                    command: "/bin/ok".into(),
                    ..Default::default()
                },
                // empty command -> dropped
                McpServerConfig {
                    name: "nocmd".into(),
                    ..Default::default()
                },
                // name contains the namespace separator -> dropped
                McpServerConfig {
                    name: "bad__name".into(),
                    command: "/bin/x".into(),
                    ..Default::default()
                },
                // url-only -> usable over HTTP
                McpServerConfig {
                    name: "you".into(),
                    url: "https://api.you.com/mcp/free".into(),
                    ..Default::default()
                },
                // both command and url -> dropped
                McpServerConfig {
                    name: "both".into(),
                    command: "/bin/x".into(),
                    url: "https://example.com/mcp".into(),
                    ..Default::default()
                },
            ],
        };
        let usable = cfg.usable_servers();
        assert_eq!(usable.len(), 2);
        assert_eq!(usable[0].name, "ok");
        assert_eq!(usable[0].transport(), Some(McpTransport::Stdio));
        assert_eq!(usable[1].name, "you");
        assert_eq!(usable[1].transport(), Some(McpTransport::Http));
    }

    #[test]
    fn parses_url_server_with_headers() {
        let cfg = McpConfig::load_from_toml(
            "[mcp]\nenabled = true\n\n[[mcp.servers]]\nname = \"you\"\nurl = \"https://api.you.com/mcp/free\"\n\n[mcp.servers.headers]\nX-Api-Key = \"secret\"\n",
        );
        assert_eq!(cfg.servers.len(), 1);
        let you = &cfg.servers[0];
        assert_eq!(you.url, "https://api.you.com/mcp/free");
        assert_eq!(
            you.headers.get("X-Api-Key").map(String::as_str),
            Some("secret")
        );
        assert_eq!(you.transport(), Some(McpTransport::Http));
        assert!(you.validation_error().is_none());
    }

    #[test]
    fn validation_error_names_both_and_neither() {
        let both = McpServerConfig {
            name: "both".into(),
            command: "/bin/x".into(),
            url: "https://example.com/mcp".into(),
            ..Default::default()
        };
        assert!(both.transport().is_none());
        assert!(both.validation_error().unwrap().contains("not both"));
        let neither = McpServerConfig {
            name: "neither".into(),
            ..Default::default()
        };
        assert!(neither.transport().is_none());
        assert!(
            neither
                .validation_error()
                .unwrap()
                .contains("set command or url")
        );
    }
}
