use crate::drivers::json_cli::NormalizedLine;
use serde_json::Value;
use std::path::Path;

pub fn build_argv(
    bin: &Path,
    prompt: &str,
    resume_id: Option<&str>,
    profile_args: &[String],
) -> Vec<String> {
    let mut argv = vec![
        bin.to_string_lossy().into_owned(),
        "-p".to_string(),
        prompt.to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];
    if let Some(id) = resume_id {
        if !id.trim().is_empty() {
            argv.push("--resume".to_string());
            argv.push(id.to_string());
        }
    }
    argv.extend(profile_args.iter().cloned());
    argv
}

pub fn parse_event(val: &Value) -> Vec<NormalizedLine> {
    let mut out = Vec::new();
    if let Some(sid) = val.get("session_id").and_then(Value::as_str) {
        if !sid.is_empty() {
            out.push(NormalizedLine::SessionId(sid.to_string()));
        }
    }
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "system" => {
            if out.is_empty() {
                out.push(NormalizedLine::Ignore);
            }
        }
        "assistant" => {
            if let Some(blocks) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    out.push(NormalizedLine::TextDelta(t.to_string()));
                                }
                            }
                        }
                        "tool_use" => {
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            let input = block.get("input").cloned().unwrap_or(Value::Null);
                            out.push(NormalizedLine::ToolCall { name, input });
                        }
                        _ => {}
                    }
                }
            }
            if out.is_empty() {
                out.push(NormalizedLine::Ignore);
            }
        }
        "user" => {
            if let Some(blocks) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let name = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let output = block.get("content").cloned().unwrap_or(Value::Null);
                        out.push(NormalizedLine::ToolResult { name, output });
                    }
                }
            }
            if out.is_empty() {
                out.push(NormalizedLine::Ignore);
            }
        }
        "result" => {
            let text = val
                .get("result")
                .and_then(Value::as_str)
                .map(str::to_string);
            let sid = val
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            out.push(NormalizedLine::ResultSummary {
                text,
                session_id: sid,
            });
        }
        _ => {}
    }
    out
}
