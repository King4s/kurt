// Port of the deployed md-indexer (deployed-src/md-indexer/index.js). Serves the
// operational Markdown browser: GET /md-index/api/{list,export,view,headings} and
// the write routes POST /md-index/api/{create,update,delete}. Filesystem walk +
// frontmatter/tag/language/category detection are reproduced byte-for-byte against
// the live prod JSON (verified: paths are full absolute with leading '/', mtime is
// ISO-millis-Z). Roots/write-root are config-driven (no hardcoding).
use crate::config::env_str;

/// Gate for the /md-index/api/* HTTP routes. Default ON; set KURT_MD_INDEX_ROUTES
/// to false/0/no/off to take the routes down without a rebuild while we watch for
/// fallout. Delete this fn plus the route block in main.rs once removal is proven safe.
pub fn routes_enabled() -> bool {
    !matches!(
        env_str("KURT_MD_INDEX_ROUTES").trim().to_lowercase().as_str(),
        "false" | "0" | "no" | "off"
    )
}
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::{err, log_err, AppState};

// ---- config ----

pub struct MdConfig {
    pub roots: Vec<String>,
    pub root_base: String,
    pub write_root: String,
    #[allow(dead_code)]
    pub base_path: String,
}
impl MdConfig {
    pub fn from_env() -> Self {
        let roots_env: Vec<String> = env_str("MD_INDEX_ROOTS")
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let roots = if roots_env.is_empty() {
            vec!["./data/knowledge".to_string()]
        } else {
            roots_env
        };
        let root_base = {
            let v = env_str("MD_INDEX_ROOT_BASE");
            if v.is_empty() { ".".to_string() } else { v }
        };
        let write_root = {
            let v = env_str("MD_WRITE_ROOT");
            if v.is_empty() { "./data/knowledge".to_string() } else { v }
        };
        MdConfig { roots, root_base, write_root, base_path: "/md-index".to_string() }
    }
}

// ---- detection helpers (verbatim) ----

fn safe_read_chunk(path: &Path, max_bytes: usize) -> String {
    match fs::File::open(path) {
        Ok(mut f) => {
            let mut buf = vec![0u8; max_bytes];
            let n = f.read(&mut buf).unwrap_or(0);
            buf.truncate(n);
            String::from_utf8_lossy(&buf).to_string()
        }
        Err(_) => String::new(),
    }
}

fn parse_frontmatter_tags(text: &str) -> Vec<String> {
    if !text.starts_with("---") {
        return vec![];
    }
    let end = match text.find("\n---") {
        Some(e) => e,
        None => return vec![],
    };
    let fm_lines: Vec<&str> = text[3..end].split('\n').map(|l| l.trim_end_matches('\r')).collect();
    for (i, line) in fm_lines.iter().enumerate() {
        let lower = line.to_lowercase();
        if !lower.trim_start().starts_with("tags") {
            continue;
        }
        // match /^tags\s*:\s*(.*)$/i
        let after_tags = line.trim_start();
        if !after_tags.to_lowercase().starts_with("tags") {
            continue;
        }
        let rest = &after_tags[4..];
        let rest = rest.trim_start();
        if !rest.starts_with(':') {
            continue;
        }
        let val = rest[1..].trim();
        if val.is_empty() || val == "null" || val == "~" || val == "[]" {
            let mut tags = vec![];
            for l in fm_lines.iter().skip(i + 1) {
                // /^\s+-\s+"?([^"\n]+)"?\s*$/
                let t = l.trim_start();
                if l.len() == t.len() || !t.starts_with('-') {
                    break;
                }
                let item = t[1..].trim();
                if item.is_empty() {
                    break;
                }
                let cleaned = item.trim_matches('"').trim().replace(['\'', '"'], "");
                if !cleaned.is_empty() && cleaned != "[]" {
                    tags.push(cleaned);
                }
            }
            return tags;
        }
        if val.starts_with('[') {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(val) {
                return arr
                    .iter()
                    .map(|t| t.as_str().unwrap_or("").replace(['\'', '"'], "").trim().to_string())
                    .filter(|t| !t.is_empty() && t != "[]" && t != "\"\"")
                    .collect();
            }
            return val
                .replace(['[', ']', '"', '\''], "")
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|t| !t.is_empty() && t != "[]")
                .collect();
        }
        return val
            .split(',')
            .map(|s| s.replace(['"', '\''], "").trim().to_string())
            .filter(|t| !t.is_empty() && t != "[]" && t != "\"\"")
            .collect();
    }
    vec![]
}

fn parse_inline_tags(text: &str) -> Vec<String> {
    for line in text.split('\n').take(40) {
        let l = line.trim_end_matches('\r');
        let lower = l.to_lowercase();
        if lower.starts_with("tags") {
            let after = &l[4..];
            let after = after.trim_start();
            if let Some(rest) = after.strip_prefix(':') {
                return rest.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            }
        }
    }
    vec![]
}

fn auto_tags_from_path(rel: &str) -> Vec<String> {
    let l = rel.to_lowercase();
    let mut tags = vec![];
    let add = |t: &str, tags: &mut Vec<String>| {
        if !tags.iter().any(|x| x == t) {
            tags.push(t.to_string());
        }
    };
    if l.contains("auth") { add("auth", &mut tags); }
    if l.contains("sso") || l.contains("oidc") { add("sso", &mut tags); }
    if l.contains("passkey") { add("passkey", &mut tags); }
    if l.contains("ticket") || l.contains("helpdesk") { add("ticketing", &mut tags); }
    if l.contains("smtp") || l.contains("imap") { add("email", &mut tags); }
    if l.contains("finance") { add("finance", &mut tags); }
    if l.contains("system") { add("system", &mut tags); }
    tags
}

fn categorize_path(rel: &str) -> &'static str {
    let lower = rel.to_lowercase();
    if lower.starts_with("products/") || lower.starts_with("frontend/") || lower.contains("buyer") { return "frontend"; }
    if lower.starts_with("auth-service/") || lower.starts_with("ops/") || lower.starts_with("ci/") || lower.contains("security") || lower.contains("deployment") || lower.contains("migration") || lower.contains("testing") || lower.contains("status") { return "system"; }
    if lower.starts_with("shared-modules/") || lower.starts_with("shared-assets/") || lower.contains("shared") { return "mid"; }
    "general"
}

fn detect_language(text: &str) -> &'static str {
    let s = text.to_lowercase();
    if s.chars().any(|c| matches!(c, 'æ' | 'ø' | 'å')) || s.contains("venlig hilsen") { return "da"; }
    if s.chars().any(|c| ('\u{0430}'..='\u{044f}').contains(&c) || c == 'ё') { return "ru"; }
    if s.chars().any(|c| ('\u{4e00}'..='\u{9faf}').contains(&c)) { return "zh"; }
    if s.chars().any(|c| ('\u{3041}'..='\u{30ff}').contains(&c)) { return "ja"; }
    if s.chars().any(|c| ('\u{ac00}'..='\u{d7a3}').contains(&c)) { return "ko"; }
    if s.chars().any(|c| ('\u{0621}'..='\u{064a}').contains(&c)) { return "ar"; }
    "en"
}

// ---- walk ----

const SKIP_DIRS: &[&str] = &[
    "/proc", "/sys", "/dev", "/run", "/var/lib/docker", "/var/lib/containerd",
    "/var/cache", "/var/log", "/tmp", "/usr", "/bin", "/sbin", "/lib", "/lib64",
    "/boot", "/snap",
];

fn is_skip_dir(dir_norm: &str) -> bool {
    SKIP_DIRS.iter().any(|s| dir_norm == *s || dir_norm.starts_with(&format!("{s}/")))
}

fn iso_millis(t: std::time::SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Utc> = t.into();
    // JS Date.toISOString(): YYYY-MM-DDTHH:MM:SS.mmmZ
    dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn collect_md_files(root_base: &str, roots: &[String]) -> Vec<Value> {
    let mut results = vec![];
    let mut stack: Vec<PathBuf> = if roots.is_empty() {
        vec![PathBuf::from(root_base)]
    } else {
        roots.iter().map(PathBuf::from).collect()
    };
    while let Some(dir) = stack.pop() {
        let dir_norm = dir.to_string_lossy().to_string();
        // Match ingest exclusions before opening even an explicitly configured root.
        if is_ingest_skip_dir(&dir_norm) {
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let full = ent.path();
            let full_s = full.to_string_lossy().to_string();
            let ft = match ent.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_dir() {
                if name.starts_with('.')
                    || full_s.contains("/node_modules")
                    || full_s.contains("/coverage")
                    || full_s.contains("/backups")
                {
                    continue;
                }
                stack.push(full);
            } else if ft.is_file() && name.to_lowercase().ends_with(".md") {
                let meta = match ent.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                // rel = full.replace(rootBase + '/', '') — JS replaces FIRST occ only.
                let needle = format!("{root_base}/");
                let rel = full_s.replacen(&needle, "", 1);
                let head = safe_read_chunk(&full, 8000);
                let mut tags: Vec<String> = vec![];
                for t in parse_frontmatter_tags(&head)
                    .into_iter()
                    .chain(parse_inline_tags(&head))
                    .chain(auto_tags_from_path(&rel))
                {
                    if !t.is_empty() && !tags.contains(&t) {
                        tags.push(t);
                    }
                }
                let mtime = meta.modified().map(iso_millis).unwrap_or_default();
                results.push(json!({
                    "path": rel,
                    "size": meta.len(),
                    "mtime": mtime,
                    "category": categorize_path(&rel),
                    "language": detect_language(&head),
                    "tags": tags,
                }));
            }
        }
    }
    results
}

// 10-min TTL cache — the walk blocks and must not re-run per request.
struct MdCache {
    key: String,
    at: Instant,
    files: Vec<Value>,
}
static MD_CACHE: Mutex<Option<MdCache>> = Mutex::new(None);
const MD_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

fn collect_md_files_cached(root_base: &str, roots: &[String]) -> Vec<Value> {
    let key = format!("{root_base}|{}", roots.join(","));
    {
        let guard = MD_CACHE.lock().unwrap();
        if let Some(c) = guard.as_ref() {
            if c.key == key && c.at.elapsed() < MD_CACHE_TTL {
                return c.files.clone();
            }
        }
    }
    let files = collect_md_files(root_base, roots);
    let mut guard = MD_CACHE.lock().unwrap();
    *guard = Some(MdCache { key, at: Instant::now(), files: files.clone() });
    files
}

fn get_pinned_paths(root_base: &str) -> Vec<String> {
    let mut pinned = vec![];
    for p in env_str("PINNED_PATHS").split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !pinned.contains(&p.to_string()) {
            pinned.push(p.to_string());
        }
    }
    let file = Path::new(root_base).join(".mdindexer-pinned.json");
    if let Ok(data) = fs::read_to_string(&file) {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&data) {
            for v in arr {
                let s = match &v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !pinned.contains(&s) {
                    pinned.push(s);
                }
            }
        }
    }
    pinned
}

fn extract_headings(full_text: &str) -> Vec<Value> {
    let mut out = vec![];
    for (i, line) in full_text.split('\n').enumerate() {
        let l = line.trim_end_matches('\r');
        let hashes = l.chars().take_while(|c| *c == '#').count();
        if (1..=4).contains(&hashes) {
            let after = &l[hashes..];
            if after.starts_with(' ') || after.starts_with('\t') {
                out.push(json!({ "level": hashes, "text": after.trim().to_string(), "line": i + 1 }));
            }
        }
    }
    out
}

// ---- gate (x-api-key path; cookie-OIDC is the dashboard slice) ----

fn md_gate(st: &AppState, headers: &HeaderMap, method: &str, subpath: &str) -> Result<(), Response> {
    let key = headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    if let Some(k) = key {
        // admin agent key
        if st.auth.md_admin_key_valid(&k) {
            return Ok(());
        }
        // scoped write key: only POST /api/create
        if method == "POST" && subpath == "/api/create" && st.auth.scoped_md_write_valid(&k) {
            return Ok(());
        }
        return Err(err(StatusCode::UNAUTHORIZED, "Authentication required"));
    }
    // No key and no cookie support here → the deployed gate falls back to cookie-OIDC
    // (dashboard slice). Agents always use x-api-key.
    Err(err(StatusCode::UNAUTHORIZED, "Authentication required"))
}

// ---- handlers ----

pub async fn list(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(e) = md_gate(&st, &headers, "GET", "/api/list") {
        return e;
    }
    let md = &st.md;
    let mut files = collect_md_files_cached(&md.root_base, &md.roots);
    let qf = q.get("q").map(|s| s.to_lowercase()).unwrap_or_default();
    let tag = q.get("tag").map(|s| s.to_lowercase()).unwrap_or_default();
    let category = q.get("category").map(|s| s.to_lowercase()).unwrap_or_default();
    let recent = q.get("recent").map(|s| s == "1").unwrap_or(false);
    if !qf.is_empty() {
        files.retain(|f| f["path"].as_str().unwrap_or("").to_lowercase().contains(&qf));
    }
    if !tag.is_empty() {
        files.retain(|f| {
            f["tags"].as_array().map(|a| a.iter().any(|t| t.as_str().unwrap_or("").to_lowercase() == tag)).unwrap_or(false)
        });
    }
    if !category.is_empty() {
        files.retain(|f| f["category"].as_str().unwrap_or("").to_lowercase() == category);
    }
    if recent {
        files.sort_by(|a, b| b["mtime"].as_str().unwrap_or("").cmp(a["mtime"].as_str().unwrap_or("")));
    }
    Json(json!({ "files": files, "pinned": get_pinned_paths(&md.root_base) })).into_response()
}

pub async fn export(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(e) = md_gate(&st, &headers, "GET", "/api/export") {
        return e;
    }
    let md = &st.md;
    let mut files = collect_md_files_cached(&md.root_base, &md.roots);
    let tag = q.get("tag").map(|s| s.to_lowercase()).unwrap_or_default();
    let category = q.get("category").map(|s| s.to_lowercase()).unwrap_or_default();
    if !tag.is_empty() {
        files.retain(|f| f["tags"].as_array().map(|a| a.iter().any(|t| t.as_str().unwrap_or("").to_lowercase() == tag)).unwrap_or(false));
    }
    if !category.is_empty() {
        files.retain(|f| f["category"].as_str().unwrap_or("").to_lowercase() == category);
    }
    Json(json!({
        "files": files,
        "exported_at": iso_millis(std::time::SystemTime::now()),
        "tag": if tag.is_empty() { Value::Null } else { json!(tag) },
        "category": if category.is_empty() { Value::Null } else { json!(category) },
    }))
    .into_response()
}

fn join_within(base: &str, rel: &str) -> Option<PathBuf> {
    // path.join(base, rel) then require startsWith(base). Reject '..'.
    if rel.contains("..") {
        return None;
    }
    let joined = Path::new(base).join(rel);
    // normalize without touching fs (lexical), then verify prefix
    let mut norm = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => return None,
            Component::CurDir => {}
            other => norm.push(other.as_os_str()),
        }
    }
    if norm.to_string_lossy().starts_with(base) {
        Some(norm)
    } else {
        None
    }
}

pub async fn view(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(e) = md_gate(&st, &headers, "GET", "/api/view") {
        return e;
    }
    let md = &st.md;
    let rel = q.get("path").cloned().unwrap_or_default();
    let offset: usize = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0);
    let lines: usize = q.get("lines").and_then(|s| s.parse().ok()).unwrap_or(200);
    if rel.is_empty() || rel.contains("..") {
        return err(StatusCode::BAD_REQUEST, "Invalid path");
    }
    let full = match join_within(&md.root_base, &rel) {
        Some(f) => f,
        None => return err(StatusCode::BAD_REQUEST, "Invalid path"),
    };
    match fs::read_to_string(&full) {
        Ok(data) => {
            let all: Vec<&str> = data.split('\n').map(|l| l.trim_end_matches('\r')).collect();
            let end = (offset + lines).min(all.len());
            let slice = if offset < all.len() { all[offset..end].join("\n") } else { String::new() };
            Json(json!({
                "path": rel, "content": slice, "total_lines": all.len(), "offset": offset, "lines": lines
            }))
            .into_response()
        }
        Err(e) => {
            log_err("md_view", &e);
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}

pub async fn headings(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(e) = md_gate(&st, &headers, "GET", "/api/headings") {
        return e;
    }
    let md = &st.md;
    let rel = q.get("path").cloned().unwrap_or_default();
    let qf = q.get("q").map(|s| s.to_lowercase()).unwrap_or_default();
    if rel.is_empty() || rel.contains("..") {
        return err(StatusCode::BAD_REQUEST, "Invalid path");
    }
    let full = match join_within(&md.root_base, &rel) {
        Some(f) => f,
        None => return err(StatusCode::BAD_REQUEST, "Invalid path"),
    };
    match fs::read_to_string(&full) {
        Ok(data) => {
            let mut hs = extract_headings(&data);
            if !qf.is_empty() {
                hs.retain(|h| h["text"].as_str().unwrap_or("").to_lowercase().contains(&qf));
            }
            Json(json!({ "path": rel, "headings": hs })).into_response()
        }
        Err(e) => {
            log_err("md_headings", &e);
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}


mod write;
pub use write::{collect_ingest_md, create, delete, read_chunk_pub, update};
#[cfg(test)]
use write::{ensure_within, extract_frontmatter_block, parse_skip_abs, slugify};
use write::is_ingest_skip_dir;

#[cfg(test)]
mod tests;
