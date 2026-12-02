use crate::core::model::Result;
use crate::mcp::tools::mcp_tools_list;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Write};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Framing {
    Line,
    ContentLength,
}

fn read_mcp_message<R: BufRead>(
    reader: &mut R,
    framing: &mut Framing,
) -> io::Result<Option<Value>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.to_ascii_lowercase().strip_prefix("content-length:") {
            *framing = Framing::ContentLength;
            let mut length: usize = rest.trim().parse().unwrap_or(0);
            loop {
                line.clear();
                let hn = reader.read_line(&mut line)?;
                if hn == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some(r) = line
                    .trim()
                    .to_ascii_lowercase()
                    .strip_prefix("content-length:")
                {
                    if let Ok(parsed) = r.trim().parse() {
                        length = parsed;
                    }
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body)?;
            let val: Value = serde_json::from_slice(&body)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(Some(val));
        }
        *framing = Framing::Line;
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        return Ok(Some(val));
    }
}

fn write_mcp_message<W: Write>(
    writer: &mut W,
    framing: Framing,
    payload: &Value,
) -> io::Result<()> {
    let raw = serde_json::to_vec(payload)?;
    match framing {
        Framing::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n", raw.len())?;
            writer.write_all(&raw)?;
        }
        Framing::Line => {
            writer.write_all(&raw)?;
            writer.write_all(b"\n")?;
        }
    }
    writer.flush()
}

/// Thin stdio MCP proxy forwarding tool calls to the running loopback daemon (`http://127.0.0.1:<port>`).
/// Supports both newline-delimited JSON and legacy LSP `Content-Length` framing.
pub async fn run_stdio_proxy(base_url: &str, token: &str) -> Result<()> {
    let client = reqwest::Client::new();
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let mut framing = Framing::Line;

    while let Some(msg) = read_mcp_message(&mut reader, &mut framing)? {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let rid = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2025-03-26");
                let proto = match requested {
                    "2024-11-05" | "2025-03-26" | "2025-06-18" => requested,
                    _ => "2025-03-26",
                };
                if let Some(id) = rid {
                    write_mcp_message(
                        &mut writer,
                        framing,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": proto,
                                "capabilities": { "tools": { "listChanged": false } },
                                "serverInfo": {
                                    "name": "zed-threads",
                                    "version": env!("CARGO_PKG_VERSION"),
                                }
                            }
                        }),
                    )?;
                }
            }
            "notifications/initialized" => continue,
            "ping" => {
                if let Some(id) = rid {
                    write_mcp_message(
                        &mut writer,
                        framing,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    )?;
                }
            }
            "tools/list" => {
                if let Some(id) = rid {
                    let tools = mcp_tools_list();
                    write_mcp_message(
                        &mut writer,
                        framing,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools } }),
                    )?;
                }
            }
            "tools/call" => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let mut tool_args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                // Propagate parent thread ID for recursive child spawning.
                if let Ok(parent_tid) = std::env::var("ZED_THREAD_ID") {
                    if !parent_tid.trim().is_empty() {
                        if let Some(obj) = tool_args.as_object_mut() {
                            obj.entry("parent_thread_id")
                                .or_insert_with(|| Value::String(parent_tid));
                        }
                    }
                }
                let url = format!("{base_url}/api/tool/{tool_name}");
                let resp = client
                    .post(&url)
                    .bearer_auth(token)
                    .json(&json!({ "arguments": tool_args }))
                    .send()
                    .await;

                let (data, is_err) = match resp {
                    Ok(r) => {
                        let ok_http = r.status().is_success();
                        let val: Value = r.json().await.unwrap_or_else(
                            |e| json!({ "ok": false, "error": format!("decode error: {e}") }),
                        );
                        let ok_body = val.get("ok").and_then(Value::as_bool).unwrap_or(ok_http);
                        (val, !(ok_http && ok_body))
                    }
                    Err(e) => (json!({ "ok": false, "error": e.to_string() }), true),
                };

                if let Some(id) = rid {
                    let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into());
                    write_mcp_message(
                        &mut writer,
                        framing,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "isError": is_err,
                            }
                        }),
                    )?;
                }
            }
            _ => {
                if let Some(id) = rid {
                    write_mcp_message(
                        &mut writer,
                        framing,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32601,
                                "message": format!("unsupported method: {method}"),
                            }
                        }),
                    )?;
                }
            }
        }
    }

    Ok(())
}
