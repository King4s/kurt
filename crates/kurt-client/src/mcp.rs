//! Minimal hand-rolled stdio JSON-RPC loop implementing exactly the MCP methods the
//! Node @modelcontextprotocol/sdk McpServer answers over stdio:
//!   initialize, notifications/initialized, tools/list, tools/call, ping.
//! Protocol version is echoed from the client's request (the SDK echoes a supported
//! version; clients send 2024-11-05 / 2025-03-26 / 2025-06-18).

use serde_json::{json, Value};
use std::io::{BufRead, Write};

/// A shim backend: identity + tool catalogue + call dispatch.
pub trait Backend {
    /// serverInfo.name in the initialize response.
    fn name(&self) -> &str;
    /// serverInfo.version in the initialize response.
    fn version(&self) -> &str;
    /// The `tools` array returned by tools/list (verbatim parity with the Node shim).
    fn tools(&self) -> Value;
    /// Handle tools/call. Returns the full MCP result object, i.e. `{content:[...]}`
    /// on success or `{content:[...],isError:true}` on failure — the backend owns all
    /// success/error shaping so it matches the Node handler byte-for-byte.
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
            Err(_) => continue,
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
                // Unknown method with an id -> JSON-RPC "method not found".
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
