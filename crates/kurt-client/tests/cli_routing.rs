use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

type RecordedReq = (String, Value);

struct StubServer {
    addr: String,
    reqs: Arc<Mutex<Vec<RecordedReq>>>,
    _handle: thread::JoinHandle<()>,
}

fn start_stub(expected_requests: usize) -> StubServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
    let addr = format!("http://{}", listener.local_addr().unwrap());
    let reqs: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let reqs_bg = Arc::clone(&reqs);
    let handle = thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                break;
            }
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body_buf = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body_buf);
            let body: Value = serde_json::from_slice(&body_buf).unwrap_or(Value::Null);
            reqs_bg.lock().unwrap().push((path, body));

            let resp_body = r#"{"results":[],"total":0,"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    StubServer {
        addr,
        reqs,
        _handle: handle,
    }
}

fn kurt_cmd(stub: &StubServer, aliases: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kurt"));
    cmd.env("KURT_API_URL", &stub.addr)
        .env("KURT_API_KEY", "test-dummy-key")
        .env("KURT_CONFIG", "/nonexistent-kurt-test.toml")
        .env("KURT_PROJECT_ALIASES", aliases);
    cmd
}

#[test]
fn search_alias_selection_is_deterministic() {
    let stub = start_stub(10);
    for _ in 0..10 {
        let out = kurt_cmd(&stub, r#"{"app":"App","apple":"Apple"}"#)
            .args(["search", "apple notes"])
            .output()
            .expect("run kurt search");
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    }
    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 10);
    for (path, body) in reqs.iter() {
        assert_eq!(path, "/api/agent/knowledge/search");
        assert_eq!(body["project"], "Apple");
    }
}

#[test]
fn projectless_search_uses_search_endpoint_and_preserves_limit() {
    let stub = start_stub(1);
    let out = kurt_cmd(&stub, r#"{"app":"App","apple":"Apple"}"#)
        .args(["search", "notes", "--limit", "50"])
        .output()
        .expect("run kurt search");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "/api/agent/knowledge/search");
    assert_eq!(reqs[0].1["query"], "notes");
    assert_eq!(reqs[0].1["limit"], 50);
    assert!(reqs[0].1.get("project").is_none());
}

#[test]
fn mcp_projectless_search_uses_search_endpoint_and_preserves_limit() {
    let stub = start_stub(1);
    let mut child = kurt_cmd(&stub, r#"{"app":"App","apple":"Apple"}"#)
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kurt mcp serve");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"kurt_search","arguments":{"query":"notes","limit":50}}})
        )
        .unwrap();
    }
    let out = child.wait_with_output().expect("wait kurt mcp serve");
    assert!(out.status.success());

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "/api/agent/knowledge/search");
    assert_eq!(reqs[0].1["query"], "notes");
    assert_eq!(reqs[0].1["limit"], 50);
    assert!(reqs[0].1.get("project").is_none());
}

#[test]
fn session_start_normalizes_project_alias() {
    let stub = start_stub(1);
    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args(["session", "start", "--session-id", "demo", "--project", "apple"])
        .output()
        .expect("run kurt session start");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "/api/agent/sessions/start");
    assert_eq!(reqs[0].1["project"], "Orchard Team");
}

#[test]
fn mcp_malformed_json_emits_parse_error() {
    let stub = start_stub(0);
    let mut child = kurt_cmd(&stub, "{}")
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kurt mcp serve");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{{not-valid-json").unwrap();
    }
    let out = child.wait_with_output().expect("wait kurt mcp serve");
    assert!(out.status.success());
    let resp: Value = serde_json::from_slice(&out.stdout).expect("json error response");
    assert_eq!(resp["error"]["code"], -32700);
    assert_eq!(resp["id"], Value::Null);
}

#[test]
fn cli_decisions_normalizes_project_alias() {
    let stub = start_stub(1);
    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args(["decisions", "print colors", "--project", "apple", "--format", "json"])
        .output()
        .expect("run kurt decisions");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "/api/agent/decisions");
    assert_eq!(reqs[0].1["topic"], "print colors");
    assert_eq!(reqs[0].1["project"], "Orchard Team");
}

#[test]
fn mcp_decisions_infers_alias_deterministically() {
    let stub = start_stub(1);
    let mut child = kurt_cmd(&stub, r#"{"app":"App","apple":"Apple"}"#)
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kurt mcp serve");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"kurt_decisions","arguments":{"topic":"apple print","limit":5}}})
        )
        .unwrap();
    }
    let out = child.wait_with_output().expect("wait kurt mcp serve");
    assert!(out.status.success());

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "/api/agent/decisions");
    assert_eq!(reqs[0].1["topic"], "apple print");
    assert_eq!(reqs[0].1["project"], "Apple");
    assert_eq!(reqs[0].1["limit"], 5);
}

#[test]
fn cli_search_fast_dedup_and_lifecycle_routes() {
    let stub = start_stub(5);

    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args(["search", "notes", "--fast", "--dedup", "--limit", "5"])
        .output()
        .expect("run kurt search --fast --dedup");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args(["retract", "42", "--reason", "obsolete", "--superseded-by", "99"])
        .output()
        .expect("run kurt retract");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args(["verify", "99", "--verified-against", "api:health", "--confidence", "0.95"])
        .output()
        .expect("run kurt verify");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args(["reconcile", "--project", "apple", "--ids", "1,2", "--limit", "10", "--dry-run"])
        .output()
        .expect("run kurt reconcile");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args(["audit", "--project", "apple", "--stale-days", "14", "--limit", "15"])
        .output()
        .expect("run kurt audit");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 5);
    assert_eq!(reqs[0].0, "/api/agent/knowledge/search");
    assert_eq!(reqs[0].1["fast"], true);
    assert_eq!(reqs[0].1["dedup_by_doc"], true);
    assert_eq!(reqs[1].0, "/api/agent/facts/42/retract");
    assert_eq!(reqs[1].1["reason"], "obsolete");
    assert_eq!(reqs[1].1["superseded_by"], 99);
    assert_eq!(reqs[2].0, "/api/agent/facts/99/verify");
    assert_eq!(reqs[2].1["verified_against"], "api:health");
    assert_eq!(reqs[3].0, "/api/agent/observe/reconcile-pending");
    assert_eq!(reqs[3].1["project"], "Orchard Team");
    assert_eq!(reqs[3].1["fact_ids"], json!([1, 2]));
    assert_eq!(reqs[3].1["dry_run"], true);
    assert_eq!(reqs[4].0, "/api/agent/facts/audit");
    assert_eq!(reqs[4].1["project"], "Orchard Team");
    assert_eq!(reqs[4].1["stale_days"], 14);
    assert_eq!(reqs[4].1["limit"], 15);
}

#[test]
fn mcp_exposes_12_tools_and_dispatches_audit() {
    let stub = start_stub(1);
    let mut child = kurt_cmd(&stub, "{}")
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kurt mcp serve");

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"kurt_audit","arguments":{"stale_days":30}}})
        )
        .unwrap();
    }
    let out = child.wait_with_output().expect("wait kurt mcp serve");
    assert!(out.status.success());
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["result"]["tools"].as_array().unwrap().len(), 13);

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "/api/agent/facts/audit");
    assert_eq!(reqs[0].1["stale_days"], 30);
}

#[test]
fn cli_digest_sends_payload_and_dry_run() {
    let stub = start_stub(1);
    let out = kurt_cmd(&stub, r#"{"apple":"Orchard Team"}"#)
        .args([
            "digest",
            "--text",
            "Deployed Postgres 16 with shared_buffers 1GB.",
            "--project",
            "apple",
            "--source",
            "session:demo",
            "--max",
            "2",
            "--dry-run",
        ])
        .output()
        .expect("run kurt digest");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let reqs = stub.reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].0, "/api/agent/digest");
    assert_eq!(reqs[0].1["project"], "Orchard Team");
    assert_eq!(reqs[0].1["source"], "session:demo");
    assert_eq!(reqs[0].1["max_candidates"], 2);
    assert_eq!(reqs[0].1["dry_run"], true);
}
