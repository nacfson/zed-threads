use crate::core::model::{BrokerError, Result};
use crate::zed::LEGACY_AGENT_NAMES;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

const KEYBIND_COMBO: &str = "ctrl-alt-shift-t";
const KEYBIND_ACTION: &str = "agent::NewTerminalThread";

pub fn shell_quote_posix(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

pub fn terminal_init_command_for(launcher_path: &str) -> String {
    format!("eval \"$({} terminal-init)\"", shell_quote_posix(launcher_path))
}

pub fn load_jsonc(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(Value::Object(Map::new()));
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    json5::from_str(&raw).map_err(|e| {
        BrokerError::InvalidArgument(format!("failed to parse JSONC '{}': {e}", path.display()))
    })
}

fn strip_legacy_agent_servers(root: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    if let Some(Value::Object(servers)) = root.get_mut("agent_servers") {
        let to_remove: Vec<String> = servers
            .iter()
            .filter_map(|(k, v)| {
                let legacy_name = LEGACY_AGENT_NAMES.contains(&k.as_str());
                let legacy_cmd = v
                    .get("command")
                    .and_then(Value::as_str)
                    .map(|c| c.ends_with("zed-threads-launch"))
                    .unwrap_or(false);
                (legacy_name || legacy_cmd).then(|| k.clone())
            })
            .collect();
        for key in to_remove {
            servers.remove(&key);
            changed = true;
        }
        if servers.is_empty() {
            root.remove("agent_servers");
        }
    }
    changed
}

/// Merge `context_servers["zed-threads"]` and `agent.terminal_init_command` into Zed `settings.json`
/// (JSONC-safe), stripping legacy `agent_servers`.
pub fn merge_zed_settings(path: &Path, launcher_path: &str, backup: bool) -> Result<Value> {
    let parsed = load_jsonc(path)?;
    let mut root = match parsed {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    if backup && path.exists() {
        let bak = path.with_file_name(format!(
            "{}.bak-zed-threads",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("settings.json")
        ));
        if !bak.exists() {
            fs::copy(path, &bak)?;
        }
    }

    strip_legacy_agent_servers(&mut root);

    let agent = root
        .entry("agent")
        .or_insert_with(|| Value::Object(Map::new()));
    if !agent.is_object() {
        *agent = Value::Object(Map::new());
    }
    if let Value::Object(map) = agent {
        map.insert(
            "terminal_init_command".to_string(),
            Value::String(terminal_init_command_for(launcher_path)),
        );
    }

    let ctx_servers = root
        .entry("context_servers")
        .or_insert_with(|| Value::Object(Map::new()));
    if !ctx_servers.is_object() {
        *ctx_servers = Value::Object(Map::new());
    }
    if let Value::Object(map) = ctx_servers {
        map.insert(
            "zed-threads".to_string(),
            json!({
                "settings": {
                    "launcher_path": launcher_path
                }
            }),
        );
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let out = Value::Object(root);
    write_pretty_json_preserve_inode(path, &out)?;
    Ok(out)
}

pub fn unmerge_zed_settings(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let parsed = load_jsonc(path)?;
    let Value::Object(mut root) = parsed else {
        return Ok(false);
    };

    let mut changed = strip_legacy_agent_servers(&mut root);

    if let Some(Value::Object(agent)) = root.get_mut("agent") {
        let is_ours = agent
            .get("terminal_init_command")
            .and_then(Value::as_str)
            .map(|s| s.contains("zed-threads-launch"))
            .unwrap_or(false);
        if is_ours {
            agent.remove("terminal_init_command");
            changed = true;
        }
        if agent.is_empty() {
            root.remove("agent");
        }
    }

    if let Some(Value::Object(ctx)) = root.get_mut("context_servers") {
        if ctx.remove("zed-threads").is_some() {
            changed = true;
        }
        if ctx.is_empty() {
            root.remove("context_servers");
        }
    }

    if changed {
        write_pretty_json_preserve_inode(path, &Value::Object(root))?;
    }
    Ok(changed)
}

fn is_legacy_external_agent_binding(val: &Value) -> bool {
    match val {
        Value::Array(arr) => {
            arr.first().and_then(Value::as_str) == Some("agent::NewExternalAgentThread")
                && arr
                    .get(1)
                    .and_then(|v| v.get("agent"))
                    .and_then(Value::as_str)
                    == Some("zed-threads")
        }
        _ => false,
    }
}

/// Idempotently ensure `ctrl-alt-shift-t` -> `agent::NewTerminalThread` exists in Zed `keymap.json`.
pub fn merge_zed_keymap(path: &Path) -> Result<Value> {
    let parsed = if path.exists() {
        load_jsonc(path)?
    } else {
        Value::Array(Vec::new())
    };
    let mut entries = match parsed {
        Value::Array(a) => a,
        _ => Vec::new(),
    };

    let mut found = false;
    for item in &mut entries {
        if let Value::Object(obj) = item {
            if let Some(Value::Object(bindings)) = obj.get_mut("bindings") {
                if let Some(existing) = bindings.get(KEYBIND_COMBO) {
                    if existing.as_str() == Some(KEYBIND_ACTION) {
                        found = true;
                        break;
                    }
                    if is_legacy_external_agent_binding(existing) {
                        bindings.insert(
                            KEYBIND_COMBO.to_string(),
                            Value::String(KEYBIND_ACTION.to_string()),
                        );
                        found = true;
                        break;
                    }
                }
            }
        }
    }

    if !found {
        entries.push(json!({
            "bindings": {
                KEYBIND_COMBO: KEYBIND_ACTION
            }
        }));
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let out = Value::Array(entries);
    write_pretty_json_preserve_inode(path, &out)?;
    Ok(out)
}

/// Remove `ctrl-alt-shift-t` binding installed by zed-threads from Zed `keymap.json`.
pub fn unmerge_zed_keymap(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let parsed = load_jsonc(path)?;
    let Value::Array(entries) = parsed else {
        return Ok(false);
    };

    let mut changed = false;
    let mut kept = Vec::new();
    for item in entries {
        if let Value::Object(mut obj) = item {
            if let Some(Value::Object(bindings)) = obj.get_mut("bindings") {
                let is_ours = match bindings.get(KEYBIND_COMBO) {
                    Some(Value::String(s)) => s == KEYBIND_ACTION,
                    Some(v) => is_legacy_external_agent_binding(v),
                    None => false,
                };
                if is_ours {
                    bindings.remove(KEYBIND_COMBO);
                    changed = true;
                    if bindings.is_empty() && obj.len() == 1 {
                        continue;
                    }
                }
            }
            kept.push(Value::Object(obj));
        } else {
            kept.push(item);
        }
    }

    if changed {
        write_pretty_json_preserve_inode(path, &Value::Array(kept))?;
    }
    Ok(changed)
}

pub fn update_extensions_index(index_path: &Path, version: &str) -> Result<()> {
    let mut data = if index_path.exists() {
        load_jsonc(index_path)?
    } else {
        json!({
            "extensions": {},
            "themes": {},
            "icon_themes": {},
            "languages": {}
        })
    };

    if !data.is_object() {
        data = json!({
            "extensions": {},
            "themes": {},
            "icon_themes": {},
            "languages": {}
        });
    }

    let entry = json!({
        "manifest": {
            "id": "zed-threads",
            "name": "Zed Threads",
            "version": version,
            "schema_version": 1,
            "description": "Standalone local broker daemon, MCP server, and pull-only terminal attach for Zed and remote coding agents.",
            "repository": "https://github.com/nacfson/zed-threads",
            "authors": ["nacfson"],
            "lib": {
                "kind": "Rust",
                "version": "0.7.0"
            },
            "themes": [],
            "icon_themes": [],
            "languages": [],
            "grammars": {},
            "language_servers": {},
            "context_servers": {
                "zed-threads": {}
            },
            "slash_commands": {
                "threads": {
                    "description": "List, create, inspect, message, or delete managed broker threads",
                    "requires_argument": false
                }
            },
            "snippets": null,
            "capabilities": []
        },
        "dev": false
    });

    if let Value::Object(ref mut map) = data {
        map.entry("themes").or_insert_with(|| json!({}));
        map.entry("icon_themes").or_insert_with(|| json!({}));
        map.entry("languages").or_insert_with(|| json!({}));
        let exts = map.entry("extensions").or_insert_with(|| json!({}));
        if let Value::Object(ext_map) = exts {
            ext_map.insert("zed-threads".to_string(), entry);
        }
    }

    if let Some(parent) = index_path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_pretty_json_atomic(index_path, &data)
}

pub fn remove_from_extensions_index(index_path: &Path) -> Result<bool> {
    if !index_path.exists() {
        return Ok(false);
    }
    let mut data = load_jsonc(index_path)?;
    let removed = data
        .get_mut("extensions")
        .and_then(Value::as_object_mut)
        .and_then(|exts| exts.remove("zed-threads"))
        .is_some();
    if removed {
        write_pretty_json_atomic(index_path, &data)?;
    }
    Ok(removed)
}

// Zed watches settings.json and keymap.json by file inode on Linux; replacing via rename breaks hot-reload.
fn write_pretty_json_preserve_inode(path: &Path, value: &Value) -> Result<()> {
    if path.exists() {
        let text = serde_json::to_string_pretty(value)? + "\n";
        fs::write(path, text)?;
        return Ok(());
    }
    write_pretty_json_atomic(path, value)
}

fn write_pretty_json_atomic(path: &Path, value: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)? + "\n";
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("json"),
        ulid::Ulid::new()
    ));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
