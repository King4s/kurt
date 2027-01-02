//! Standalone loopback HTTP server for the Kurt Command Deck (`kurt ui`).
//!
//! Binds strictly to `127.0.0.1:<port>`, embeds the zero-dependency obsidian/cyan
//! SVG HUD assets, and proxies only allowlisted API subpaths via `Kurt::raw_request`
//! so the API key never leaves the local binary.

use crate::Kurt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;

const INDEX_HTML: &str = include_str!("../ui/index.html");
const HUD_CSS: &str = include_str!("../ui/hud.css");
const CHARTS_JS: &str = include_str!("../ui/charts.js");
const APP_JS: &str = include_str!("../ui/app.js");

const MAX_BODY_BYTES: usize = 256 * 1024;

/// Strictly allowlisted API subpaths exposed through `/local-api/<path>`.
pub fn allowed_proxy_path(path: &str) -> bool {
    let p = path.trim_start_matches('/').split('?').next().unwrap_or("");
    if matches!(
        p,
        "telemetry"
            | "projects"
            | "facts/audit"
            | "observe/reconcile-pending"
            | "decisions"
            | "knowledge/search"
            | "digest"
            | "brain/candidates"
            | "brain/promote"
            | "brain/reject"
    ) {
        return true;
    }
    if let Some(rest) = p.strip_prefix("facts/") {
        let mut parts = rest.split('/');
        let id = parts.next().unwrap_or("");
        let action = parts.next().unwrap_or("");
        return parts.next().is_none()
            && !id.is_empty()
            && id.chars().all(|c| c.is_ascii_digit())
            && matches!(action, "verify" | "retract" | "move");
    }
    false
}

/// Parses `Content-Length` case-insensitively from HTTP header lines.
pub(crate) fn extract_content_length(headers: &[String]) -> usize {
    for line in headers {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(n) = val.trim().parse::<usize>() {
                    return n.min(MAX_BODY_BYTES);
                }
            }
        }
    }
    0
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        status_reason(status),
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn open_in_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn handle_conn(kurt: &Kurt, mut stream: TcpStream) {
    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(_) => return,
    };
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/");

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        headers.push(line);
    }

    let content_len = extract_content_length(&headers);
    let body_opt = if content_len > 0 {
        let mut buf = vec![0u8; content_len];
        if reader.read_exact(&mut buf).is_err() {
            write_response(&mut stream, 400, "application/json", br#"{"error":"incomplete body"}"#);
            return;
        }
        String::from_utf8(buf).ok()
    } else {
        None
    };

    if method == "GET" {
        match path {
            "/" | "/index.html" => {
                write_response(&mut stream, 200, "text/html; charset=utf-8", INDEX_HTML.as_bytes());
                return;
            }
            "/hud.css" => {
                write_response(&mut stream, 200, "text/css; charset=utf-8", HUD_CSS.as_bytes());
                return;
            }
            "/charts.js" => {
                write_response(&mut stream, 200, "application/javascript; charset=utf-8", CHARTS_JS.as_bytes());
                return;
            }
            "/app.js" => {
                write_response(&mut stream, 200, "application/javascript; charset=utf-8", APP_JS.as_bytes());
                return;
            }
            _ => {}
        }
    }

    if let Some(sub) = path.strip_prefix("/local-api/") {
        if !allowed_proxy_path(sub) {
            write_response(
                &mut stream,
                404,
                "application/json",
                br#"{"error":"endpoint not allowed via local UI proxy"}"#,
            );
            return;
        }
        if method != "GET" && method != "POST" {
            write_response(&mut stream, 405, "application/json", br#"{"error":"method not allowed"}"#);
            return;
        }
        let api_path = format!("/{sub}");
        match kurt.raw_request(method, &api_path, body_opt) {
            Ok((status, resp_body)) => {
                write_response(&mut stream, status, "application/json", resp_body.as_bytes());
            }
            Err(e) => {
                let msg = serde_json::json!({ "error": e }).to_string();
                write_response(&mut stream, 502, "application/json", msg.as_bytes());
            }
        }
        return;
    }

    write_response(&mut stream, 404, "text/plain; charset=utf-8", b"Not Found");
}

/// Starts the standalone loopback HTTP UI server on `127.0.0.1:<port>`.
pub fn serve_ui(kurt: Arc<Kurt>, port: u16, open_browser: bool) -> Result<(), String> {
    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr)
        .map_err(|e| format!("failed to bind {addr}: {e}"))?;
    let url = format!("http://{addr}");
    eprintln!("kurt ui listening on {url} (loopback only, press Ctrl+C to stop)");
    if open_browser {
        open_in_browser(&url);
    }
    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let k = Arc::clone(&kurt);
                thread::spawn(move || handle_conn(&k, stream));
            }
            Err(e) => {
                eprintln!("kurt ui accept error: {e}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_proxy_path_enforces_strict_allowlist() {
        for ok in [
            "telemetry",
            "/telemetry",
            "projects",
            "facts/audit",
            "facts/42/verify",
            "facts/42/retract",
            "facts/42/move",
            "observe/reconcile-pending",
            "decisions",
            "knowledge/search",
            "digest",
            "brain/candidates",
            "brain/promote",
            "brain/reject",
        ] {
            assert!(allowed_proxy_path(ok), "expected allowed: {ok}");
        }
        for bad in [
            "",
            "write",
            "delete",
            "health",
            "facts/abc/verify",
            "facts/42/delete",
            "facts/42/verify/extra",
            "../etc/passwd",
        ] {
            assert!(!allowed_proxy_path(bad), "expected rejected: {bad}");
        }
    }

    #[test]
    fn extract_content_length_parses_case_insensitively() {
        let headers = vec![
            "Host: 127.0.0.1:3118\r\n".to_string(),
            "content-length: 123\r\n".to_string(),
        ];
        assert_eq!(extract_content_length(&headers), 123);
        let huge = vec!["Content-Length: 999999999\r\n".to_string()];
        assert_eq!(extract_content_length(&huge), MAX_BODY_BYTES);
        assert_eq!(extract_content_length(&[]), 0);
    }
}
