//! Blocking HTTP client shared by the shims. MCP stdio is sequential, so no async.

use std::time::Duration;

/// A completed HTTP response: status code + raw body text.
pub struct Resp {
    pub status: u16,
    pub text: String,
}

/// One shared blocking client (connection reuse, rustls) with a 30s default timeout.
/// Individual calls may override the timeout.
pub fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("build reqwest client")
}

/// Perform a request. `headers` are (name, value) pairs. Returns the status and body,
/// or an Err(String) for transport-level failures (mirrors fetch/axios rejecting).
pub fn request(
    client: &reqwest::blocking::Client,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<String>,
    timeout: Option<Duration>,
) -> Result<Resp, String> {
    let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut req = client.request(m, url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    if let Some(b) = body {
        req = req.body(b);
    }
    if let Some(t) = timeout {
        req = req.timeout(t);
    }
    let res = req.send().map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let text = res.text().map_err(|e| e.to_string())?;
    Ok(Resp { status, text })
}

/// Percent-encode exactly like JavaScript's encodeURIComponent: everything is
/// escaped except A-Z a-z 0-9 and - _ . ! ~ * ' ( ). Used for query params so the
/// wire bytes match the Node shims (which build query strings with encodeURIComponent).
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}
