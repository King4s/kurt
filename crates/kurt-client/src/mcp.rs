//! Minimal hand-rolled stdio JSON-RPC loop implementing the MCP methods:
//!   initialize, notifications/initialized, tools/list, tools/call, ping.
//! Protocol version is echoed from the client's request.

use serde_json::{json, Value};
use std::io::{BufRead, Write};

/// A shim backend: identity + tool catalogue + call dispatch.
pub trait Backend {
    /// serverInfo.name in the initialize response.
    fn name(&self) -> &str;
    /// serverInfo.version in the initialize response.
    fn version(&self) -> &str;
    /// The `tools` array returned by tools/list.
    fn tools(&self) -> Value;
    /// Handle tools/call. Returns the full MCP result object, i.e. `{content:[...]}`
    /// on success or `{content:[...],isError:true}` on failure.
    fn call(&self, name: &str, args: &Value) -> Value;
    /// Optional stderr "ready" line printed at startup.
    fn ready_message(&self) -> Option<String> {
        None
    }
}

/// Serve a backend over the given reader/writer until EOF. Used by the binary with
/// stdin/stdout; parameterised so integration tests can drive it in-process too.
pub fn serve<B: Backend, R: BufRead, W: Write>(backend: &B, reader: R, mut writer: W) {
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": "Parse error" }
                });
                let _ = writeln!(writer, "{}", serde_json::to_string(&err_resp).unwrap());
                let _ = writer.flush();
                continue;
            }
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();

        let result: Option<Value> = match method {
            "initialize" => {
                let pv = msg
                    .get("params")
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                Some(json!({
                    "protocolVersion": pv,
                    "capabilities": { "tools": { "listChanged": true } },
                    "serverInfo": { "name": backend.name(), "version": backend.version() },
                }))
            }
            "tools/list" => Some(json!({ "tools": backend.tools() })),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let empty = json!({});
                let args = params.get("arguments").unwrap_or(&empty);
                Some(backend.call(name, args))
            }
            "ping" => Some(json!({})),
            // Notifications (no response) — includes notifications/initialized.
            m if m.starts_with("notifications/") => None,
            _ => None,
        };

        // Only respond to requests (those carrying an id). Notifications get nothing.
        if let Some(id) = id {
            let response = if let Some(result) = result {
                json!({ "jsonrpc": "2.0", "id": id, "result": result })
            } else {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Method not found: {method}") }
                })
            };
            let _ = writeln!(writer, "{}", serde_json::to_string(&response).unwrap());
            let _ = writer.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Dummy;
    impl Backend for Dummy {
        fn name(&self) -> &str { "dummy" }
        fn version(&self) -> &str { "0.1.0" }
        fn tools(&self) -> Value { json!([]) }
        fn call(&self, _name: &str, _args: &Value) -> Value { json!({"content": []}) }
    }

    #[test]
    fn malformed_json_returns_parse_error_and_stream_continues() {
        let input = "{not json\n{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n";
        let mut out = Vec::new();
        serve(&Dummy, Cursor::new(input), &mut out);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["error"]["code"], -32700);
        assert_eq!(lines[0]["id"], Value::Null);
        assert_eq!(lines[1]["id"], 7);
        assert_eq!(lines[1]["result"], json!({}));
    }
}
