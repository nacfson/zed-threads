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
        "run".to_string(),
        "--format".to_string(),
        "json".to_string(),
    ];
    if let Some(id) = resume_id {
        if !id.trim().is_empty() {
            argv.push("--session".to_string());
            argv.push(id.to_string());
        }
    }
    argv.extend(profile_args.iter().cloned());
    argv.push(prompt.to_string());
    argv
}

pub fn parse_event(val: &Value) -> Vec<NormalizedLine> {
    let mut out = Vec::new();
    if let Some(sid) = val
        .get("sessionID")
        .or_else(|| val.get("session_id"))
        .and_then(Value::as_str)
    {
        if !sid.is_empty() {
            out.push(NormalizedLine::SessionId(sid.to_string()));
        }
    }
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text" => {
            if let Some(t) = val
                .get("part")
                .and_then(|p| p.get("text"))
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
            {
                if !t.is_empty() {
                    out.push(NormalizedLine::TextDelta(t.to_string()));
                }
            }
        }
        "tool_use" => {
            let part = val.get("part").unwrap_or(val);
            let name = part
                .get("tool")
                .or_else(|| part.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            if let Some(state) = part.get("state") {
                if let Some(input) = state.get("input") {
                    out.push(NormalizedLine::ToolCall {
                        name: name.clone(),
                        input: input.clone(),
                    });
                }
                if let Some(output) = state.get("output") {
                    out.push(NormalizedLine::ToolResult {
                        name: Some(name),
                        output: output.clone(),
                    });
                }
            } else {
                out.push(NormalizedLine::ToolCall {
                    name,
                    input: part.get("input").cloned().unwrap_or(Value::Null),
                });
            }
        }
        "step_start" | "step_finish" if out.is_empty() => {
            out.push(NormalizedLine::Ignore);
        }
        _ => {}
    }
    out
}
