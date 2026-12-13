//! Device-level MCP server definitions (ADR-mcp-servers-join-as-engine-clients-behind-the-gate): the strict,
//! hand-editable `mcp.json` under the data directory — one `mcpServers`
//! map, credentials-pattern file (0600, repaired on load), and a malformed
//! file (bad JSON, unknown keys, an impossible transport mix) fails
//! startup loudly instead of silently dropping servers. Values store
//! unexpanded `${VAR}` forms; nothing here touches the environment.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use crate::EngineError;

pub(crate) const FILE_NAME: &str = "mcp.json";

/// Default server startup timeout (ADR-mcp-servers-join-as-engine-clients-behind-the-gate): a server that cannot
/// initialize within this window is skipped for the Turn.
pub(crate) const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 10_000;
/// Default per-call timeout (ADR-mcp-servers-join-as-engine-clients-behind-the-gate): one `tools/call`'s hard wall.
pub(crate) const DEFAULT_TOOL_TIMEOUT_MS: u64 = 60_000;

/// One server's transport: a stdio child or a Streamable HTTP endpoint.
/// The config file discriminates by field — `command` means stdio, `url`
/// means HTTP; defining both (or neither) is an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        bearer_token_env_var: Option<String>,
    },
}

/// One `mcpServers` entry: its transport plus the shared per-server
/// fields. Parsed strictly — an unknown key anywhere in the entry is an
/// error, so a typo'd field can never silently disable a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpServer {
    pub(crate) transport: ServerTransport,
    pub(crate) enabled: bool,
    pub(crate) startup_timeout_ms: u64,
    pub(crate) tool_timeout_ms: u64,
    pub(crate) enabled_tools: Vec<String>,
    pub(crate) disabled_tools: Vec<String>,
}

fn default_enabled() -> bool {
    true
}

fn default_startup_timeout_ms() -> u64 {
    DEFAULT_STARTUP_TIMEOUT_MS
}

fn default_tool_timeout_ms() -> u64 {
    DEFAULT_TOOL_TIMEOUT_MS
}

/// Does this server's filter set mount `tool` (ADR-mcp-servers-join-as-engine-clients-behind-the-gate)? An empty
/// `enabledTools` mounts everything; a non-empty one mounts only its
/// entries; `disabledTools` always wins — the safer reading when both
/// mention a tool.
impl McpServer {
    pub(crate) fn allows_tool(&self, tool: &str) -> bool {
        allows_tool(&self.enabled_tools, &self.disabled_tools, tool)
    }
}

pub(super) fn allows_tool(enabled: &[String], disabled: &[String], tool: &str) -> bool {
    !disabled.iter().any(|name| name == tool)
        && (enabled.is_empty() || enabled.iter().any(|name| name == tool))
}

/// The fields each transport accepts — the strictness set for the
/// entry-level parse (shared fields included).
fn transport_keys(transport: &ServerTransport) -> Vec<&'static str> {
    let shared = [
        "enabled",
        "startupTimeoutMs",
        "toolTimeoutMs",
        "enabledTools",
        "disabledTools",
    ];
    let owned: &[&str] = match transport {
        ServerTransport::Stdio { .. } => &["command", "args", "env", "cwd"],
        ServerTransport::Http { .. } => &["url", "headers", "bearerTokenEnvVar"],
    };
    let mut keys = owned.to_vec();
    keys.extend_from_slice(&shared);
    keys
}

/// The flat on-disk entry shape for one transport — its own fields plus
/// the shared ones, strict (`deny_unknown_fields` as the backstop behind
/// the manual key check, which owns the error wording).
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FlatStdio {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_startup_timeout_ms")]
    startup_timeout_ms: u64,
    #[serde(default = "default_tool_timeout_ms")]
    tool_timeout_ms: u64,
    #[serde(default)]
    enabled_tools: Vec<String>,
    #[serde(default)]
    disabled_tools: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FlatHttp {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    bearer_token_env_var: Option<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_startup_timeout_ms")]
    startup_timeout_ms: u64,
    #[serde(default = "default_tool_timeout_ms")]
    tool_timeout_ms: u64,
    #[serde(default)]
    enabled_tools: Vec<String>,
    #[serde(default)]
    disabled_tools: Vec<String>,
}

/// Parse one server entry strictly. The wire shape is flat — transport
/// fields beside the shared ones — so the transport is detected first
/// (`command` vs `url`), the entry's keys checked against that transport's
/// strict set, and only then deserialized.
pub(crate) fn parse_server(name: &str, value: &serde_json::Value) -> Result<McpServer, String> {
    let map = value
        .as_object()
        .ok_or_else(|| format!("server {name:?} must be a JSON object"))?;
    let stdio = map.contains_key("command");
    let http = map.contains_key("url");
    let transport = match (stdio, http) {
        (true, false) => ServerTransport::Stdio {
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        },
        (false, true) => ServerTransport::Http {
            url: String::new(),
            headers: BTreeMap::new(),
            bearer_token_env_var: None,
        },
        (true, true) => {
            return Err(format!(
                "server {name:?} defines both `command` (stdio) and `url` (http); \
pick one transport"
            ));
        }
        (false, false) => {
            return Err(format!(
                "server {name:?} needs either `command` (stdio) or `url` (http)"
            ));
        }
    };
    let expected = transport_keys(&transport);
    if let Some(key) = map.keys().find(|key| !expected.contains(&key.as_str())) {
        return Err(format!(
            "unknown field {key:?} in server {name:?} (expected one of {})",
            expected
                .iter()
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let malformed = |error: serde_json::Error| format!("server {name:?} is malformed: {error}");
    if stdio {
        let flat: FlatStdio = serde_json::from_value(value.clone()).map_err(malformed)?;
        Ok(McpServer {
            transport: ServerTransport::Stdio {
                command: flat.command,
                args: flat.args,
                env: flat.env,
                cwd: flat.cwd,
            },
            enabled: flat.enabled,
            startup_timeout_ms: flat.startup_timeout_ms,
            tool_timeout_ms: flat.tool_timeout_ms,
            enabled_tools: flat.enabled_tools,
            disabled_tools: flat.disabled_tools,
        })
    } else {
        let flat: FlatHttp = serde_json::from_value(value.clone()).map_err(malformed)?;
        Ok(McpServer {
            transport: ServerTransport::Http {
                url: flat.url,
                headers: flat.headers,
                bearer_token_env_var: flat.bearer_token_env_var,
            },
            enabled: flat.enabled,
            startup_timeout_ms: flat.startup_timeout_ms,
            tool_timeout_ms: flat.tool_timeout_ms,
            enabled_tools: flat.enabled_tools,
            disabled_tools: flat.disabled_tools,
        })
    }
}

/// Serialize one server back to its flat entry shape — defaults omitted,
/// non-defaults explicit (the hand-editable round-trip form).
pub(crate) fn server_to_value(server: &McpServer) -> serde_json::Value {
    let mut value = match &server.transport {
        ServerTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let mut value = serde_json::json!({ "command": command });
            let object = value.as_object_mut().unwrap();
            if !args.is_empty() {
                object.insert("args".into(), serde_json::json!(args));
            }
            if !env.is_empty() {
                object.insert("env".into(), serde_json::json!(env));
            }
            if let Some(cwd) = cwd {
                object.insert("cwd".into(), serde_json::json!(cwd));
            }
            value
        }
        ServerTransport::Http {
            url,
            headers,
            bearer_token_env_var,
        } => {
            let mut value = serde_json::json!({ "url": url });
            let object = value.as_object_mut().unwrap();
            if !headers.is_empty() {
                object.insert("headers".into(), serde_json::json!(headers));
            }
            if let Some(var) = bearer_token_env_var {
                object.insert("bearerTokenEnvVar".into(), serde_json::json!(var));
            }
            value
        }
    };
    let object = value.as_object_mut().unwrap();
    if !server.enabled {
        object.insert("enabled".into(), serde_json::json!(false));
    }
    if server.startup_timeout_ms != DEFAULT_STARTUP_TIMEOUT_MS {
        object.insert(
            "startupTimeoutMs".into(),
            serde_json::json!(server.startup_timeout_ms),
        );
    }
    if server.tool_timeout_ms != DEFAULT_TOOL_TIMEOUT_MS {
        object.insert(
            "toolTimeoutMs".into(),
            serde_json::json!(server.tool_timeout_ms),
        );
    }
    if !server.enabled_tools.is_empty() {
        object.insert(
            "enabledTools".into(),
            serde_json::json!(server.enabled_tools),
        );
    }
    if !server.disabled_tools.is_empty() {
        object.insert(
            "disabledTools".into(),
            serde_json::json!(server.disabled_tools),
        );
    }
    value
}

pub(crate) fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Parse the whole file: `{ "mcpServers": { ... } }`, unknown top-level
/// keys rejected, each entry strictly parsed with its name in the error.
pub(crate) fn parse_file(bytes: &[u8]) -> Result<BTreeMap<String, McpServer>, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct FileShape {
        #[serde(rename = "mcpServers", default)]
        servers: HashMap<String, serde_json::Value>,
    }
    let file: FileShape =
        serde_json::from_slice(bytes).map_err(|error| format!("not a valid mcp.json: {error}"))?;
    let mut servers = BTreeMap::new();
    for (name, value) in file.servers {
        // A name outside `[A-Za-z0-9_-]` would make the two-level tool name
        // ambiguous — rejected here and at save time (ADR-mcp-servers-join-as-engine-clients-behind-the-gate).
        if !valid_server_name(&name) {
            return Err(format!(
                "server name {name:?} is invalid: names use [A-Za-z0-9_-] only"
            ));
        }
        servers.insert(name.clone(), parse_server(&name, &value)?);
    }
    Ok(servers)
}

#[derive(Debug)]
pub(crate) struct McpStore {
    path: PathBuf,
    servers: BTreeMap<String, McpServer>,
}

impl McpStore {
    /// Loads the file. A missing file is the empty state; a present but
    /// malformed file is a startup error naming the path (the credentials
    /// pattern — this file steers child processes, silent fallback would
    /// hide a broken config).
    pub(crate) fn load(data_dir: &Path) -> Result<Self, EngineError> {
        let path = data_dir.join(FILE_NAME);
        let servers = match std::fs::metadata(&path) {
            Ok(metadata) => {
                ensure_private_permissions(&path, &metadata)?;
                let bytes = std::fs::read(&path)?;
                parse_file(&bytes).map_err(|error| {
                    EngineError::Other(format!(
                        "mcp config file {} is malformed; fix or remove it manually: {error}",
                        path.display()
                    ))
                })?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, servers })
    }

    /// The current (last-good) definitions.
    pub(super) fn get(&self) -> &BTreeMap<String, McpServer> {
        &self.servers
    }

    /// Re-read the file: a hand edit while holt runs lands here, so a
    /// Turn started later serves it. A file that went bad keeps the
    /// last-good set and returns the validation error — the Settings
    /// page surfaces it without the engine losing its working set.
    pub(super) fn refresh(&mut self) -> Result<BTreeMap<String, McpServer>, String> {
        let servers = match std::fs::read(&self.path) {
            Ok(bytes) => parse_file(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.to_string()),
        };
        Ok(std::mem::replace(&mut self.servers, servers))
    }

    pub(super) fn save(&mut self, servers: BTreeMap<String, McpServer>) -> Result<(), EngineError> {
        persist(&self.path, &servers)?;
        self.servers = servers;
        Ok(())
    }
}

fn persist(path: &Path, servers: &BTreeMap<String, McpServer>) -> Result<(), EngineError> {
    let mut file = serde_json::Map::new();
    let entries: serde_json::Map<String, serde_json::Value> = servers
        .iter()
        .map(|(name, server)| (name.clone(), server_to_value(server)))
        .collect();
    file.insert("mcpServers".into(), serde_json::Value::Object(entries));
    let bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(file))
        .map_err(|error| EngineError::Other(error.to_string()))?;
    let parent = path
        .parent()
        .ok_or_else(|| EngineError::Other("mcp config path has no parent".into()))?;
    let temp = parent.join(format!(".{FILE_NAME}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map_err(|error| {
        EngineError::Other(format!(
            "could not save mcp config {}: {error}",
            path.display()
        ))
    })
}

#[cfg(unix)]
fn ensure_private_permissions(
    path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<(), EngineError> {
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| {
                EngineError::Other(format!(
                    "could not secure mcp config file {}: {error}",
                    path.display()
                ))
            },
        )?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_permissions(
    _path: &Path,
    _metadata: &std::fs::Metadata,
) -> Result<(), EngineError> {
    Ok(())
}

/// Expand `${VAR}` and `${VAR:-default}` against the live environment
/// (ADR-mcp-servers-join-as-engine-clients-behind-the-gate): config values are stored unexpanded and resolved at run
/// time — connect time for the pool. An unset variable with a default
/// uses the default; an unset variable without one keeps the literal
/// (and joins the returned missing list, which the caller logs as a
/// warning — a missing variable must be visible, never silently empty).
/// A set-but-empty variable counts as unset, matching `:-` shell
/// semantics.
pub(crate) fn expand_env(value: &str) -> (String, Vec<String>) {
    let mut expanded = String::with_capacity(value.len());
    let mut missing = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        expanded.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // An unterminated `${` is plain text.
            expanded.push_str(&rest[start..]);
            return (expanded, missing);
        };
        let token = &after[..end];
        let (name, default) = match token.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (token, None),
        };
        let resolved = std::env::var(name).ok().filter(|value| !value.is_empty());
        match resolved.as_deref().or(default) {
            Some(value) => expanded.push_str(value),
            None => {
                expanded.push_str(&rest[start..start + 2 + end + 1]);
                missing.push(name.to_string());
            }
        }
        rest = &after[end + 1..];
    }
    expanded.push_str(rest);
    (expanded, missing)
}

/// The credential-shaped name fragments stripped from a stdio child's
/// inherited environment (ADR-mcp-servers-join-as-engine-clients-behind-the-gate): an arbitrary server binary must not
/// read host credentials by default. Matched case-insensitively anywhere
/// in the variable name.
const CREDENTIAL_SHAPES: [&str; 5] = ["TOKEN", "SECRET", "PASSWORD", "KEY", "AUTH"];

pub(crate) fn is_credential_shaped(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    CREDENTIAL_SHAPES.iter().any(|shape| upper.contains(shape))
}

/// The stdio child's environment: Holt's own, minus credential-shaped
/// variables, plus the server's `env` block verbatim — explicitly setting
/// one is the opt-in that passes a credential through (ADR-mcp-servers-join-as-engine-clients-behind-the-gate).
pub(crate) fn sanitize_child_env(
    explicit: &BTreeMap<String, String>,
) -> std::collections::HashMap<String, String> {
    let mut env = std::collections::HashMap::new();
    for (name, value) in std::env::vars() {
        if !is_credential_shaped(&name) {
            env.insert(env_key(name), value);
        }
    }
    for (name, value) in explicit {
        env.insert(env_key(name.clone()), value.clone());
    }
    env
}

pub(super) fn local_env(
    path: String,
    extra: &[(&str, &str)],
) -> std::collections::HashMap<String, String> {
    let mut env = sanitize_child_env(&BTreeMap::new());
    env.retain(|key, _| {
        matches!(
            key.as_str(),
            "HOME"
                | "USERPROFILE"
                | "LOCALAPPDATA"
                | "APPDATA"
                | "SYSTEMROOT"
                | "WINDIR"
                | "COMSPEC"
                | "PATHEXT"
                | "TEMP"
                | "TMP"
                | "TMPDIR"
                | "LANG"
                | "LC_ALL"
                | "DISPLAY"
                | "WAYLAND_DISPLAY"
                | "XDG_RUNTIME_DIR"
                | "XDG_CACHE_HOME"
        )
    });
    env.insert("PATH".into(), path);
    for (name, value) in extra {
        env.insert(env_key((*name).to_owned()), (*value).to_owned());
    }
    env
}

/// Windows environment names are case-insensitive — `PATH`, `Path`, and
/// `path` are one variable — and `env::vars()` yields the stored casing
/// (typically `Path`). Fold every name to uppercase there so the child's
/// environment map holds each variable once and an explicit set OVERRIDES
/// its inherited spelling instead of sitting beside it (a duplicate key
/// in the spawned env block resolves nondeterministically). Unix names
/// are case-sensitive and pass through untouched.
pub(crate) fn env_key(name: String) -> String {
    if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: serde_json::Value) -> Result<BTreeMap<String, McpServer>, String> {
        parse_file(serde_json::to_string(&json).unwrap().as_bytes())
    }

    #[test]
    fn a_missing_file_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = McpStore::load(dir.path()).unwrap();
        assert!(store.get().is_empty());
    }

    #[test]
    fn expansion_resolves_defaults_and_keeps_missing_literals() {
        unsafe {
            std::env::set_var("HOLT_MCP_EXPAND_SET", "resolved");
            std::env::remove_var("HOLT_MCP_EXPAND_UNSET");
            std::env::set_var("HOLT_MCP_EXPAND_EMPTY", "");
        }
        // Set resolves.
        assert_eq!(
            expand_env("pre-${HOLT_MCP_EXPAND_SET}-post").0,
            "pre-resolved-post"
        );
        // Unset with a default uses it; empty counts as unset.
        assert_eq!(
            expand_env("${HOLT_MCP_EXPAND_UNSET:-fallback}").0,
            "fallback"
        );
        assert_eq!(
            expand_env("${HOLT_MCP_EXPAND_EMPTY:-fallback}").0,
            "fallback"
        );
        // Unset without a default keeps the literal and reports the miss.
        let (value, missing) = expand_env("keep-${HOLT_MCP_EXPAND_UNSET}-literal");
        assert_eq!(value, "keep-${HOLT_MCP_EXPAND_UNSET}-literal");
        assert_eq!(missing, vec!["HOLT_MCP_EXPAND_UNSET".to_string()]);
        // Multiple references and no-variable text pass through.
        let (value, missing) = expand_env("$HOME ${HOLT_MCP_EXPAND_SET} ${HOLT_MCP_EXPAND_SET}");
        assert_eq!(value, "$HOME resolved resolved");
        assert!(missing.is_empty());
        // An unterminated `${` is plain text.
        assert_eq!(expand_env("a ${ b").0, "a ${ b");
        // A default containing `:` splits only on the first `:-`.
        assert_eq!(
            expand_env("${HOLT_MCP_EXPAND_UNSET:-http://x/y}").0,
            "http://x/y"
        );
    }

    #[test]
    fn credential_shaped_names_strip_unless_explicitly_set() {
        for stripped in [
            "MY_TOKEN",
            "GITHUB_TOKEN",
            "API_KEY",
            "SSH_AUTH_SOCK",
            "DB_PASSWORD",
            "CLIENT_SECRET",
            "lowercase_token",
            "TOKENIZER_PATH",
        ] {
            assert!(is_credential_shaped(stripped), "{stripped} must strip");
        }
        for kept in ["PATH", "HOME", "LANG", "TMPDIR", "SHELL", "USER"] {
            assert!(!is_credential_shaped(kept), "{kept} must survive");
        }
        let explicit: BTreeMap<String, String> =
            [("MY_TOKEN".to_string(), "granted".to_string())].into();
        let env = sanitize_child_env(&explicit);
        // An explicit set is the opt-in: the value passes untouched.
        assert_eq!(env.get("MY_TOKEN").map(String::as_str), Some("granted"));
        // The inherited PATH survives under the platform's one spelling:
        // folded to `PATH` on Windows (it arrives as `Path`), as-is on
        // unix.
        assert!(
            env.keys().any(|name| name.eq_ignore_ascii_case("PATH")),
            "no PATH-shaped variable survived: {env:?}"
        );
        assert_eq!(
            env_key("Path".to_string()),
            if cfg!(windows) { "PATH" } else { "Path" }
        );
    }

    #[test]
    fn stdio_servers_parse_with_defaults() {
        let servers = parse(serde_json::json!({
            "mcpServers": {
                "example": {
                    "command": "npx",
                    "args": ["-y", "some-mcp-server"],
                    "env": { "KEY": "${VAR}" }
                }
            }
        }))
        .unwrap();
        let server = servers.get("example").unwrap();
        assert_eq!(
            server.transport,
            ServerTransport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "some-mcp-server".into()],
                env: BTreeMap::from([("KEY".into(), "${VAR}".into())]),
                cwd: None,
            }
        );
        // Defaults: enabled, 10 s startup, 60 s calls, no filters.
        assert!(server.enabled);
        assert_eq!(server.startup_timeout_ms, 10_000);
        assert_eq!(server.tool_timeout_ms, 60_000);
        assert!(server.enabled_tools.is_empty());
        assert!(server.disabled_tools.is_empty());
    }

    #[test]
    fn http_servers_parse_with_their_field_set() {
        let servers = parse(serde_json::json!({
            "mcpServers": {
                "remote": {
                    "url": "https://example.com/mcp",
                    "headers": { "X-Static": "1" },
                    "bearerTokenEnvVar": "REMOTE_TOKEN",
                    "enabled": false
                }
            }
        }))
        .unwrap();
        let server = servers.get("remote").unwrap();
        assert_eq!(
            server.transport,
            ServerTransport::Http {
                url: "https://example.com/mcp".into(),
                headers: BTreeMap::from([("X-Static".into(), "1".into())]),
                bearer_token_env_var: Some("REMOTE_TOKEN".into()),
            }
        );
        assert!(!server.enabled);
    }

    #[test]
    fn unknown_keys_are_rejected_with_the_field_named() {
        let error = parse(serde_json::json!({
            "mcpServers": { "example": { "command": "npx", "args": [], "envv": {} } }
        }))
        .unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
        assert!(error.contains("envv"), "{error}");
        assert!(error.contains("example"), "{error}");
        // An http-only key on a stdio server is just as unknown.
        let error = parse(serde_json::json!({
            "mcpServers": { "example": { "command": "npx", "bearerTokenEnvVar": "T" } }
        }))
        .unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
        // …and a stdio key on an http server.
        let error = parse(serde_json::json!({
            "mcpServers": { "example": { "url": "https://x/y", "args": [] } }
        }))
        .unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
        // Top-level typos too.
        let error = parse(serde_json::json!({ "mcpServerz": {} })).unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
    }

    #[test]
    fn transport_mixing_and_absence_are_errors() {
        let both = parse(serde_json::json!({
            "mcpServers": { "x": { "command": "npx", "url": "https://x/y" } }
        }))
        .unwrap_err();
        assert!(both.contains("both"), "{both}");
        let neither =
            parse(serde_json::json!({ "mcpServers": { "x": { "enabled": true } } })).unwrap_err();
        assert!(neither.contains("either"), "{neither}");
    }

    #[test]
    fn illegal_server_names_are_rejected() {
        let error = parse(serde_json::json!({
            "mcpServers": { "my server": { "command": "npx" } }
        }))
        .unwrap_err();
        assert!(error.contains("my server"), "{error}");
        assert!(error.contains("[A-Za-z0-9_-]"), "{error}");
    }

    #[test]
    fn save_round_trips_through_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = McpStore::load(dir.path()).unwrap();
        let mut servers = BTreeMap::new();
        servers.insert(
            "example".into(),
            parse_server(
                "example",
                &serde_json::json!({
                    "command": "npx",
                    "args": ["-y", "server"],
                    "cwd": "/tmp",
                    "toolTimeoutMs": 5000,
                    "disabledTools": ["noisy"]
                }),
            )
            .unwrap(),
        );
        store.save(servers).unwrap();
        // The reload parses the written file — round-trip proof at the
        // file seam, defaults omitted on the wire.
        let reloaded = McpStore::load(dir.path()).unwrap();
        let server = reloaded.get().get("example").unwrap();
        assert_eq!(server.tool_timeout_ms, 5000);
        assert_eq!(server.disabled_tools, vec!["noisy".to_string()]);
        assert_eq!(
            server.transport,
            ServerTransport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "server".into()],
                env: BTreeMap::new(),
                cwd: Some("/tmp".into()),
            }
        );
        assert!(
            !std::fs::read_to_string(dir.path().join(FILE_NAME))
                .unwrap()
                .contains("startupTimeoutMs")
        );
    }

    #[test]
    fn refresh_picks_up_hand_edits_and_keeps_last_good_on_breakage() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = McpStore::load(dir.path()).unwrap();
        let mut servers = BTreeMap::new();
        servers.insert(
            "one".into(),
            parse_server("one", &serde_json::json!({ "command": "x" })).unwrap(),
        );
        store.save(servers).unwrap();
        // A hand edit lands.
        std::fs::write(
            dir.path().join(FILE_NAME),
            serde_json::to_string(&serde_json::json!({
                "mcpServers": { "two": { "command": "y" } }
            }))
            .unwrap(),
        )
        .unwrap();
        store.refresh().unwrap();
        assert!(store.get().contains_key("two"));
        // A broken edit keeps the last-good set and reports the error.
        std::fs::write(dir.path().join(FILE_NAME), b"{broken").unwrap();
        let error = store.refresh().unwrap_err();
        assert!(error.contains("mcp.json"), "{error}");
        assert!(store.get().contains_key("two"));
    }

    #[test]
    fn malformed_files_fail_startup_loudly_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, b"{broken").unwrap();
        let error = McpStore::load(dir.path()).unwrap_err();
        assert!(error.to_string().contains("malformed"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
    }
}
