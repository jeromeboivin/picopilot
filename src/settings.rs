//! Claude Code settings compatibility: `~/.claude/settings.json`, then the project's
//! `.claude/settings.json` and `.claude/settings.local.json` (later files win), plus MCP servers
//! from `~/.claude.json` and the project's `.mcp.json`. Hooks in these settings files are run by
//! the Copilot runtime's own config discovery, so they are not handled here.

use std::path::{Path, PathBuf};

use copilot_sdk::types::McpServerConfig;
use copilot_sdk::IndexMap;
use serde_json::Value;

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Settings documents in precedence order (lowest first).
pub fn load(project: &Path, home: Option<&Path>) -> Vec<Value> {
    home.map(|home| home.join(".claude/settings.json"))
        .into_iter()
        .chain([
            project.join(".claude/settings.json"),
            project.join(".claude/settings.local.json"),
        ])
        .filter_map(|path| read_json(&path))
        .collect()
}

/// The `env` entries of all settings documents, later documents overriding earlier ones.
pub fn env(settings: &[Value]) -> Vec<(String, String)> {
    let mut merged = IndexMap::new();
    for document in settings {
        for (key, value) in document["env"].as_object().into_iter().flatten() {
            let value = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            merged.insert(key.clone(), value);
        }
    }
    merged.into_iter().collect()
}

/// The last `model` setting, if any.
pub fn model(settings: &[Value]) -> Option<String> {
    settings
        .iter()
        .rev()
        .find_map(|document| document["model"].as_str().map(str::to_string))
}

/// MCP servers: user scope (`~/.claude.json`), then project scope (`.mcp.json`).
/// Claude omits `"type"` for stdio servers; the SDK needs it.
/// `extra` are `--mcp-config` files, applied last.
pub fn mcp_servers(
    project: &Path,
    home: Option<&Path>,
    extra: &[PathBuf],
) -> IndexMap<String, McpServerConfig> {
    let documents = home
        .and_then(|home| read_json(&home.join(".claude.json")))
        .into_iter()
        .chain(read_json(&project.join(".mcp.json")))
        .chain(extra.iter().filter_map(|path| read_json(path)));
    servers_in(documents)
}

/// MCP servers of the `--mcp-config` files only.
pub fn mcp_config_servers(files: &[PathBuf]) -> IndexMap<String, McpServerConfig> {
    servers_in(files.iter().filter_map(|path| read_json(path)))
}

fn servers_in(documents: impl Iterator<Item = Value>) -> IndexMap<String, McpServerConfig> {
    let mut servers = IndexMap::new();
    for document in documents {
        for (name, server) in document["mcpServers"].as_object().into_iter().flatten() {
            let mut server = server.clone();
            if let Some(object) = server.as_object_mut() {
                if !object.contains_key("type") {
                    let kind = if object.contains_key("command") {
                        "stdio"
                    } else {
                        "http"
                    };
                    object.insert("type".into(), kind.into());
                }
            }
            if let Ok(server) = serde_json::from_value(server) {
                servers.insert(name.clone(), server);
            }
        }
    }
    servers
}

/// Allowlist entries exposing every tool of each configured MCP server (`server/*`).
pub fn mcp_tool_patterns(servers: &IndexMap<String, McpServerConfig>) -> Vec<String> {
    servers.keys().map(|name| format!("{name}/*")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_env_and_model_and_reads_mcp_servers() {
        let dir = std::env::temp_dir().join(format!("pp-settings-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(
            dir.join(".claude/settings.json"),
            r#"{"env":{"A":"1","B":"2"},"model":"m1"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".claude/settings.local.json"),
            r#"{"env":{"B":"3"},"model":"m2"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".mcp.json"),
            r#"{"mcpServers":{"local":{"command":"srv","args":["-x"]},"web":{"type":"http","url":"https://example.test/mcp"}}}"#,
        )
        .unwrap();
        let settings = load(&dir, None);
        assert_eq!(
            env(&settings),
            [("A".into(), "1".into()), ("B".into(), "3".into())]
        );
        assert_eq!(model(&settings).as_deref(), Some("m2"));
        let servers = mcp_servers(&dir, None, &[]);
        assert!(matches!(servers["local"], McpServerConfig::Stdio(_)));
        assert!(matches!(servers["web"], McpServerConfig::Http(_)));
        assert_eq!(
            mcp_config_servers(&[dir.join(".mcp.json")])
                .keys()
                .collect::<Vec<_>>(),
            ["local", "web"]
        );
        assert!(mcp_config_servers(&[]).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
