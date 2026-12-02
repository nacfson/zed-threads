use crate::drivers::json_cli::NormalizedLine;
use serde_json::Value;
use std::path::Path;

pub fn build_argv(
    bin: &Path,
    prompt: &str,
    resume_id: Option<&str>,
    profile_args: &[String],
) -> Vec<String> {
    let mut argv = vec![bin.to_string_lossy().into_owned(), "exec".to_string()];
    if let Some(id) = resume_id {
        if !id.trim().is_empty() {
            argv.push("resume".to_string());
            argv.push(id.to_string());
        }
    }
    argv.push("--json".to_string());
    argv.extend(profile_args.iter().cloned());
    argv.push(prompt.to_string());
    argv
}

pub fn parse_event(val: &Value) -> Vec<NormalizedLine> {
    let mut out = Vec::new();
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "thread.started" => {
            if let Some(tid) = val.get("thread_id").and_then(Value::as_str) {
                if !tid.is_empty() {
                    out.push(NormalizedLine::SessionId(tid.to_string()));
                }
            }
            if out.is_empty() {
                out.push(NormalizedLine::Ignore);
            }
        }
        "item.started" => {
            if let Some(item) = val.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("command_execution") {
                    let cmd = item.get("command").cloned().unwrap_or(Value::Null);
                    out.push(NormalizedLine::ToolCall {
                        name: "command_execution".to_string(),
                        input: cmd,
                    });
                } else {
                    out.push(NormalizedLine::Ignore);
                }
            }
        }
        "item.completed" => {
            if let Some(item) = val.get("item") {
                match item.get("type").and_then(Value::as_str).unwrap_or("") {
                    "agent_message" => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            if !t.is_empty() {
                                out.push(NormalizedLine::TextDelta(t.to_string()));
                            }
                        }
                    }
                    "command_execution" => {
                        let output = item
                            .get("aggregated_output")
                            .cloned()
                            .unwrap_or(Value::Null);
                        out.push(NormalizedLine::ToolResult {
                            name: Some("command_execution".to_string()),
                            output,
                        });
                    }
                    "mcp_tool_call" | "tool_call" => {
                        let name = item
                            .get("tool")
                            .or_else(|| item.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let output = item.get("result").cloned().unwrap_or(Value::Null);
                        out.push(NormalizedLine::ToolResult {
                            name: Some(name),
                            output,
                        });
                    }
                    _ => out.push(NormalizedLine::Ignore),
                }
            }
        }
        "turn.started" | "turn.completed" => {
            out.push(NormalizedLine::Ignore);
        }
        _ => {}
    }
    out
}
