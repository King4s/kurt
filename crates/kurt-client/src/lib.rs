//! Core client library for `kurt`: config, API calls, path validation, and optional review.

pub mod alias;
#[allow(dead_code, clippy::all)]
pub mod fang_gate;
#[allow(dead_code, clippy::all)]
pub mod fang_path_scope;
pub mod hook;
pub mod http;
pub mod mcp;
pub mod ui_server;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

const DEFAULT_API: &str = "http://127.0.0.1:3115/api/agent";
const DEFAULT_MD: &str = "http://127.0.0.1:3115/md-index/api";

/// Resolves the config file path: `KURT_CONFIG` env var, then user config dir
/// (`$HOME/.config/kurt/kurt.toml` or `%USERPROFILE%\.config\kurt\kurt.toml`),
/// then `/etc/kurt/kurt.toml`.
pub fn resolve_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("KURT_CONFIG") {
        let p = p.trim();
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let user_cfg = PathBuf::from(home).join(".config").join("kurt").join("kurt.toml");
        if user_cfg.exists() {
            return user_cfg;
        }
    }
    PathBuf::from("/etc/kurt/kurt.toml")
}

/// Which API key class an operation requires.
#[derive(Clone, Copy, PartialEq)]
pub enum Need {
    /// Read operations: a project-scoped key is sufficient (admin also works).
    Read,
    /// Write and md-index operations: requires an admin API key (otherwise 403).
    Admin,
}

pub struct Kurt {
    client: reqwest::blocking::Client,
    api: String,
    md: String,
    admin_key: String,
}

/// Minimal key=value reader for the top-level section of `kurt.toml`.
fn read_config() -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string(resolve_config_path()) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                break;
            }
            if let Some((k, v)) = line.split_once('=') {
                out.push((
                    k.trim().to_string(),
                    v.trim().trim_matches('"').to_string(),
                ));
            }
        }
    }
    out
}

/// Reads key=value entries from a named `[section]` in `kurt.toml`.
pub(crate) fn read_section(section: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let target = format!("[{section}]");
    let mut in_section = false;
    if let Ok(text) = std::fs::read_to_string(resolve_config_path()) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                in_section = line == target;
                continue;
            }
            if in_section {
                if let Some((k, v)) = line.split_once('=') {
                    out.push((
                        k.trim().trim_matches('"').to_string(),
                        v.trim().trim_matches('"').to_string(),
                    ));
                }
            }
        }
    }
    out
}

/// Appends the API path suffix if the caller provided only a base URL.
fn normalize(url: String, suffix: &str) -> String {
    let trimmed = url.trim_end_matches('/').to_string();
    if trimmed.ends_with(suffix) { trimmed } else { format!("{trimmed}{suffix}") }
}

fn cfg_get(cfg: &[(String, String)], key: &str) -> Option<String> {
    cfg.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

impl Kurt {
    pub fn new() -> Result<Self, String> {
        let cfg = read_config();
        let api = std::env::var("KURT_API_URL")
            .ok()
            .or_else(|| std::env::var("KURT_URL").ok())
            .filter(|v| !v.is_empty())
            .or_else(|| cfg_get(&cfg, "api_url"))
            .unwrap_or_else(|| DEFAULT_API.to_string());
        let md = std::env::var("MD_INDEX_URL")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| cfg_get(&cfg, "md_index_url"))
            .unwrap_or_else(|| DEFAULT_MD.to_string());
        let api = normalize(api, "/api/agent");
        let md = normalize(md, "/md-index/api");
        let admin_key = resolve_admin_key(&cfg)?;
        Ok(Self { client: http::client(), api, md, admin_key })
    }

    fn call(&self, need: Need, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        let _ = need;
        let url = if let Some(rest) = path.strip_prefix("md:") {
            format!("{}{}", self.md, rest)
        } else {
            format!("{}{}", self.api, path)
        };
        let payload = body.map(|b| b.to_string());
        let resp = http::request(
            &self.client,
            method,
            &url,
            &[("x-api-key", self.admin_key.as_str()), ("Content-Type", "application/json")],
            payload,
            Some(Duration::from_secs(60)),
        )?;
        if resp.status == 403 {
            return Err("403 — operation requires an admin API key".into());
        }
        if !(200..300).contains(&resp.status) {
            return Err(format!("HTTP {} — {}", resp.status, resp.text.chars().take(300).collect::<String>()));
        }
        serde_json::from_str(&resp.text).map_err(|e| format!("invalid JSON response: {e}"))
    }

    pub fn post_with_timeout(&self, path: &str, body: Value, timeout: Duration) -> Result<Value, String> {
        let url = format!("{}{}", self.api, path);
        let resp = http::request(
            &self.client,
            "POST",
            &url,
            &[("x-api-key", self.admin_key.as_str()), ("Content-Type", "application/json")],
            Some(body.to_string()),
            Some(timeout),
        )?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("HTTP {}", resp.status));
        }
        serde_json::from_str(&resp.text).map_err(|e| format!("invalid JSON response: {e}"))
    }

    /// Raw loopback-proxy helper used by `kurt ui`; never exposes the API key to callers.
    pub fn raw_request(&self, method: &str, api_path: &str, body: Option<String>) -> Result<(u16, String), String> {
        let url = format!("{}{}", self.api, api_path);
        let resp = http::request(
            &self.client,
            method,
            &url,
            &[("x-api-key", self.admin_key.as_str()), ("Content-Type", "application/json")],
            body,
            Some(Duration::from_secs(60)),
        )?;
        Ok((resp.status, resp.text))
    }

    pub fn health(&self) -> Result<Value, String> { self.call(Need::Read, "GET", "/health", None) }
    pub fn projects(&self) -> Result<Value, String> { self.call(Need::Read, "GET", "/projects", None) }

    pub fn query(&self, question: &str, project: Option<&str>, max_files: Option<i64>) -> Result<Value, String> {
        let mut b = json!({ "question": question });
        if let Some(p) = project { b["project"] = json!(p); }
        if let Some(m) = max_files { b["max_files"] = json!(m); }
        self.call(Need::Read, "POST", "/query", Some(b))
    }

    pub fn search(&self, query: &str, project: Option<&str>, limit: Option<i64>) -> Result<Value, String> {
        self.search_with_options(query, project, limit, false, false)
    }

    pub fn search_with_options(
        &self,
        query: &str,
        project: Option<&str>,
        limit: Option<i64>,
        fast: bool,
        dedup_by_doc: bool,
    ) -> Result<Value, String> {
        let mut b = json!({ "query": query });
        if let Some(p) = project.map(str::trim).filter(|p| !p.is_empty()) {
            b["project"] = json!(p);
        }
        if let Some(l) = limit {
            b["limit"] = json!(l);
        }
        if fast {
            b["fast"] = json!(true);
        }
        if dedup_by_doc {
            b["dedup_by_doc"] = json!(true);
        }
        self.call(Need::Read, "POST", "/knowledge/search", Some(b))
    }

    pub fn facts(
        &self,
        subject: Option<&str>,
        project: Option<&str>,
        query: Option<&str>,
        include_invalidated: bool,
        limit: Option<i64>,
    ) -> Result<Value, String> {
        let mut b = json!({});
        if let Some(s) = subject { b["subject"] = json!(s); }
        if let Some(p) = project { b["project"] = json!(p); }
        if let Some(q) = query { b["query"] = json!(q); }
        if include_invalidated { b["include_invalidated"] = json!(true); }
        if let Some(l) = limit { b["limit"] = json!(l); }
        self.call(Need::Read, "POST", "/facts", Some(b))
    }

    pub fn observe(&self, body: Value) -> Result<Value, String> {
        self.call(Need::Admin, "POST", "/observe", Some(body))
    }

    pub fn retract_fact(
        &self,
        id: i64,
        reason: Option<&str>,
        superseded_by: Option<i64>,
        agent: Option<&str>,
    ) -> Result<Value, String> {
        let mut b = json!({});
        if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            b["reason"] = json!(r);
        }
        if let Some(sb) = superseded_by {
            b["superseded_by"] = json!(sb);
        }
        if let Some(a) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            b["agent"] = json!(a);
        }
        self.call(Need::Admin, "POST", &format!("/facts/{id}/retract"), Some(b))
    }

    pub fn verify_fact(
        &self,
        id: i64,
        verified_against: Option<&str>,
        confidence: Option<f64>,
        agent: Option<&str>,
    ) -> Result<Value, String> {
        let mut b = json!({});
        if let Some(v) = verified_against.map(str::trim).filter(|s| !s.is_empty()) {
            b["verified_against"] = json!(v);
        }
        if let Some(c) = confidence {
            b["confidence"] = json!(c);
        }
        if let Some(a) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            b["agent"] = json!(a);
        }
        self.call(Need::Admin, "POST", &format!("/facts/{id}/verify"), Some(b))
    }

    pub fn move_fact(
        &self,
        id: i64,
        project: Option<&str>,
        subject: Option<&str>,
        agent: Option<&str>,
    ) -> Result<Value, String> {
        let mut b = json!({
            "project": project.map(str::trim).filter(|s| !s.is_empty()),
        });
        if let Some(s) = subject.map(str::trim).filter(|s| !s.is_empty()) {
            b["subject"] = json!(s);
        }
        if let Some(a) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            b["agent"] = json!(a);
        }
        self.call(Need::Admin, "POST", &format!("/facts/{id}/move"), Some(b))
    }

    pub fn reconcile_pending(
        &self,
        fact_ids: Option<Vec<i64>>,
        project: Option<&str>,
        limit: Option<i64>,
        dry_run: bool,
    ) -> Result<Value, String> {
        let mut b = json!({ "dry_run": dry_run });
        if let Some(ids) = fact_ids.filter(|v| !v.is_empty()) {
            b["fact_ids"] = json!(ids);
        }
        if let Some(p) = project.map(str::trim).filter(|s| !s.is_empty()) {
            b["project"] = json!(p);
        }
        if let Some(l) = limit {
            b["limit"] = json!(l);
        }
        self.call(Need::Admin, "POST", "/observe/reconcile-pending", Some(b))
    }

    pub fn facts_audit(
        &self,
        project: Option<&str>,
        stale_days: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Value, String> {
        let mut b = json!({});
        if let Some(p) = project.map(str::trim).filter(|s| !s.is_empty()) {
            b["project"] = json!(p);
        }
        if let Some(d) = stale_days {
            b["stale_days"] = json!(d);
        }
        if let Some(l) = limit {
            b["limit"] = json!(l);
        }
        self.call(Need::Read, "POST", "/facts/audit", Some(b))
    }

    pub fn digest(
        &self,
        text: &str,
        project: Option<&str>,
        source: Option<&str>,
        max_candidates: Option<i64>,
        dry_run: bool,
    ) -> Result<Value, String> {
        let mut b = json!({ "text": text, "dry_run": dry_run });
        if let Some(p) = project.map(str::trim).filter(|s| !s.is_empty()) {
            b["project"] = json!(p);
        }
        if let Some(src) = source.map(str::trim).filter(|s| !s.is_empty()) {
            b["source"] = json!(src);
        }
        if let Some(m) = max_candidates {
            b["max_candidates"] = json!(m);
        }
        self.call(Need::Read, "POST", "/digest", Some(b))
    }

    pub fn decisions(
        &self,
        topic: Option<&str>,
        project: Option<&str>,
        limit: Option<i64>,
        include_superseded: bool,
    ) -> Result<Value, String> {
        let mut b = json!({});
        if let Some(t) = topic.map(str::trim).filter(|t| !t.is_empty()) {
            b["topic"] = json!(t);
        }
        if let Some(p) = project.map(str::trim).filter(|p| !p.is_empty()) {
            b["project"] = json!(p);
        }
        if let Some(l) = limit {
            b["limit"] = json!(l);
        }
        if include_superseded {
            b["include_superseded"] = json!(true);
        }
        self.call(Need::Read, "POST", "/decisions", Some(b))
    }

    pub fn md_view(&self, path: &str) -> Result<Value, String> {
        self.call(Need::Admin, "GET", &format!("md:/view?path={}", urlencode(path)), None)
    }

    pub fn session_start(&self, session_id: &str, project: &str, tool: &str) -> Result<Value, String> {
        self.call(Need::Read, "POST", "/sessions/start",
            Some(json!({ "session_id": session_id, "project": project, "tool_name": tool })))
    }

    pub fn session_end(&self, session_id: &str, summary: Option<&str>) -> Result<Value, String> {
        let mut b = json!({ "session_id": session_id });
        if let Some(s) = summary { b["summary"] = json!(s); }
        self.call(Need::Read, "POST", "/sessions/end", Some(b))
    }

    pub fn md_list(&self, q: &str) -> Result<Value, String> {
        self.call(Need::Admin, "GET", &format!("md:/list?q={}", urlencode(q)), None)
    }

    /// Writes a note after path validation, dry-run scope check, and post-write retrievability check.
    pub fn write(&self, path: &str, content: &str, project: &str, description: &str, tags: Vec<String>)
        -> Result<(Value, Option<String>), String>
    {
        if let Some(problem) = self.precheck_path(path)? {
            return Err(problem);
        }
        let body = json!({
            "path": path, "content": content, "project": project,
            "description": description, "tags": tags
        });
        let mut probe = body.clone();
        probe["dry_run"] = json!(true);
        let pre = self.call(Need::Admin, "POST", "/write", Some(probe))?;
        if pre.get("dry_run").and_then(Value::as_bool) != Some(true) {
            return Ok((pre, self.verify_retrievable(path, project)));
        }
        if let Some(w) = pre.get("warning").and_then(Value::as_str) {
            return Err(format!("rejected, nothing written — {w}"));
        }
        let res = self.call(Need::Admin, "POST", "/write", Some(body))?;
        Ok((res, self.verify_retrievable(path, project)))
    }

    /// Deletes a note (file + index) via POST /delete. Server refuses paths outside write_root.
    pub fn delete(&self, path: &str) -> Result<Value, String> {
        self.call(Need::Admin, "POST", "/delete", Some(json!({ "path": path })))
    }

    /// Optional advisory review before writing (requires `KURT_JEV_API_KEY` or `jev_api_key`).
    pub fn jev_review(&self, content: &str, project: &str) -> Vec<String> {
        let Some(jev) = jev_cfg() else { return Vec::new() };
        let names: Vec<String> = self.projects().ok()
            .and_then(|v| v.get("projects").and_then(Value::as_array).map(|a| a.iter().filter_map(|p| p.get("name").and_then(Value::as_str)).map(String::from).collect()))
            .unwrap_or_default();
        let excerpt: String = content.chars().take(20_000).collect();
        let body = json!({
            "model": jev.model,
            "state": { "note": excerpt, "project_given": project },
            "questions": jev_review_questions(&names),
        });
        let resp = http::request(
            &self.client, "POST", &jev.url,
            &[("Authorization", &format!("Bearer {}", jev.key)), ("Content-Type", "application/json")],
            Some(body.to_string()), Some(Duration::from_secs(30)),
        );
        match resp {
            Ok(r) if (200..300).contains(&r.status) => serde_json::from_str::<Value>(&r.text)
                .map(|v| jev_review_parse(&v, project)).unwrap_or_default(),
            Ok(r) => vec![format!("Review skipped: HTTP {} from {}", r.status, jev.url)],
            Err(e) => vec![format!("Review skipped: {e}")],
        }
    }

    /// Optional contradiction check against up to 5 related notes before writing.
    pub fn jev_contradictions(&self, content: &str, project: &str, description: &str, own_path: &str) -> Vec<String> {
        let Some(jev) = jev_cfg() else { return Vec::new() };
        let q = if description.trim().is_empty() {
            content.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim_start_matches('#').trim().to_string()
        } else { description.to_string() };
        if q.is_empty() { return Vec::new() }
        let Ok(found) = self.search(&q, Some(project), Some(12)) else { return Vec::new() };
        let mut existing: Vec<(String, String)> = Vec::new();
        for r in found.get("results").and_then(Value::as_array).cloned().unwrap_or_default() {
            let path = r.pointer("/document/source_path").and_then(Value::as_str).unwrap_or("").to_string();
            let text = r.get("chunk_text").and_then(Value::as_str).unwrap_or("");
            if path.is_empty() || path == own_path { continue; }
            match existing.iter_mut().find(|(s, _)| *s == path) {
                Some((_, t)) => { if t.chars().count() < 2_000 { t.push('\n'); t.push_str(text); } }
                None => { if existing.len() < 5 { existing.push((path, text.to_string())); } }
            }
        }
        if existing.is_empty() { return Vec::new() }
        let new_note: String = content.chars().take(6_000).collect();
        let body = json!({
            "model": jev.model,
            "state": {
                "new_note": new_note,
                "existing": existing.iter().map(|(s, t)| json!({ "path": s, "text": t.chars().take(2_000).collect::<String>() })).collect::<Vec<_>>()
            },
            "questions": jev_contradiction_questions(existing.len()),
        });
        let resp = http::request(
            &self.client, "POST", &jev.url,
            &[("Authorization", &format!("Bearer {}", jev.key)), ("Content-Type", "application/json")],
            Some(body.to_string()), Some(Duration::from_secs(30)),
        );
        match resp {
            Ok(r) if (200..300).contains(&r.status) => serde_json::from_str::<Value>(&r.text)
                .map(|v| jev_contradiction_parse(&v, &existing.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>())).unwrap_or_default(),
            Ok(r) => vec![format!("Contradiction check skipped: HTTP {}", r.status)],
            Err(e) => vec![format!("Contradiction check skipped: {e}")],
        }
    }

    fn precheck_path(&self, path: &str) -> Result<Option<String>, String> {
        if path.len() > 4096 {
            return Ok(Some(format!("rejected — \"{path}\" is too long (>4096 bytes).")));
        }
        match fang_path_scope::validate_relative_note_path(path.as_bytes()) {
            0 => Ok(None),
            1 => Ok(Some("rejected — path is empty.".into())),
            2 => Ok(Some(format!("rejected — \"{path}\" must be relative (cannot start with \"/\")."))),
            3 => Ok(Some(format!(
                "rejected — \"{path}\" must be nested (at least one \"/\") relative to KURT_WRITE_ROOT."
            ))),
            4 => Ok(Some(format!("rejected — \"{path}\" cannot contain \"..\"."))),
            5 => Ok(Some(format!("rejected — \"{path}\" contains invalid characters (backslash/control bytes)."))),
            _ => Ok(Some(format!("rejected — \"{path}\" exceeds 512 bytes."))),
        }
    }

    fn verify_retrievable(&self, path: &str, project: &str) -> Option<String> {
        let stem = PathBuf::from(path).file_stem()?.to_string_lossy().to_string();
        let found = self.search(&stem, Some(project), Some(20)).ok()?;
        let hit = found
            .get("results")?
            .as_array()?
            .iter()
            .any(|r| r.pointer("/document/source_path").and_then(Value::as_str) == Some(path));
        if hit {
            None
        } else {
            Some(format!(
                "WARNING: the note was written and indexed, but could not be found again by \
                 search in project \"{project}\". The path \"{path}\" is likely outside the \
                 project's registered scope. Use a path under a registered project \
                 (e.g. \"my-project/docs/...\")."
            ))
        }
    }
}

struct JevCfg { url: String, key: String, model: String }

fn jev_cfg() -> Option<JevCfg> {
    let cfg = read_config();
    let env = |n: &str| std::env::var(n).ok().filter(|v| !v.trim().is_empty());
    let key = env("KURT_JEV_API_KEY").or_else(|| env("TYPESAFE_API_KEY")).or_else(|| cfg_get(&cfg, "jev_api_key"))?;
    Some(JevCfg {
        url: env("KURT_JEV_URL").or_else(|| cfg_get(&cfg, "jev_url")).unwrap_or_else(|| "https://api.typesafe.ai/v1/systemone".into()),
        key,
        model: env("KURT_JEV_MODEL").or_else(|| cfg_get(&cfg, "jev_model")).unwrap_or_else(|| "jev-1.13.0".into()),
    })
}

pub fn jev_review_questions(projects: &[String]) -> Value {
    let mut candidates = serde_json::Map::new();
    for p in projects {
        candidates.insert(p.clone(), Value::Null);
    }
    candidates.insert("none".into(), json!("The note does not match any listed project"));
    json!({
        "method": {
            "type": "noul",
            "instructions": "Does `note` state HOW and WHEN its measurements and claims were obtained (a date, source, and command/query so a reader can reproduce them)?",
            "criteria": {
                "true": "Includes concrete dates, sources, or commands alongside claims.",
                "false": "Numbers or claims are stated without date, source, or verification method."
            }
        },
        "state": {
            "type": "noul",
            "instructions": "Does `note` assert a mutable current system state (deployed version, running commit, access grant) phrased as a timeless fact without a date or validity window?",
            "criteria": {
                "true": "e.g. 'main is db60f9f' or 'container runs 1.13' without 'as of <date>'.",
                "false": "States are dated ('as of 2026-01-15 ...') or note only covers measurements/decisions/methods."
            }
        },
        "project": {
            "type": "choice",
            "instructions": "Which registered project does `note` describe? Judge by content rather than `project_given`.",
            "criteria": candidates
        }
    })
}

pub fn jev_contradiction_questions(n: usize) -> Value {
    let mut q = serde_json::Map::new();
    for i in 0..n {
        q.insert(format!("mod{i}"), json!({
            "type": "noul",
            "instructions": format!("Does `new_note` assert something incompatible with `existing[{i}].text` about the same topic (different count, root cause, state, or conclusion) such that both cannot be true simultaneously?"),
            "criteria": {
                "true": "Same subject with incompatible claims.",
                "false": "Different subject, compatible detail, or agreement."
            }
        }));
    }
    Value::Object(q)
}

pub fn jev_contradiction_parse(v: &Value, paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        if let Some(p) = v.pointer(&format!("/answers/mod{i}/noul")).and_then(Value::as_f64) {
            if p >= 0.8 {
                out.push(format!("Review: note may contradict \"{path}\" (P={p:.2}). Update or mark the older note as superseded."));
            }
        }
    }
    out
}

/// Maps review answers to advisory warnings. Project mismatch threshold is 0.6.
pub fn jev_review_parse(v: &Value, project: &str) -> Vec<String> {
    let mut out = Vec::new();
    let noul = |k: &str| v.pointer(&format!("/answers/{k}/noul")).and_then(Value::as_f64);
    if let Some(p) = noul("method") {
        if p < 0.5 {
            out.push(format!("Review: note does not state how/when claims were verified (P(method)={p:.2}). Add date, source, and command/query."));
        }
    }
    if let Some(p) = noul("state") {
        if p > 0.7 {
            out.push(format!("Review: note asserts a mutable current state without a date (P={p:.2}). Date it or record it via `kurt observe`."));
        }
    }
    let choice = v.pointer("/answers/project/choice").and_then(Value::as_str).unwrap_or("");
    let conf = v.pointer("/answers/project/confidence").and_then(Value::as_f64).unwrap_or(0.0);
    if !choice.is_empty() && choice != "none" && conf >= 0.6 && !choice.eq_ignore_ascii_case(project) {
        out.push(format!("Review: content looks like project \"{choice}\" (confidence {conf:.2}), not \"{project}\". Check --project and path."));
    }
    out
}

/// Resolves the API key from env vars or `kurt.toml` (never hardcoded or container-exec'd).
fn resolve_admin_key(cfg: &[(String, String)]) -> Result<String, String> {
    for var in ["KURT_API_KEY", "AGENT_ADMIN_API_KEYS", "AGENT_API_KEYS"] {
        if let Ok(raw) = std::env::var(var) {
            if let Some(k) = raw.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
                return Ok(k.to_string());
            }
        }
    }
    for key in ["admin_key", "api_key"] {
        if let Some(v) = cfg_get(cfg, key).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            return Ok(v);
        }
    }
    if let Some(f) = cfg_get(cfg, "admin_key_file") {
        if let Ok(t) = std::fs::read_to_string(&f) {
            let t = t.trim();
            if !t.is_empty() {
                return Ok(t.to_string());
            }
        }
    }
    Err(format!(
        "kurt: missing API key. Set KURT_API_KEY (or AGENT_ADMIN_API_KEYS / AGENT_API_KEYS), \
         or configure admin_key / admin_key_file in {}.",
        resolve_config_path().display()
    ))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

#[cfg(test)]
mod jev_tests {
    use super::*;

    #[test]
    fn review_warns_on_missing_method_undated_state_and_wrong_project() {
        let q = jev_review_questions(&["web-app".into(), "docs-service".into()]);
        assert_eq!(q["project"]["criteria"].as_object().unwrap().len(), 3, "two projects + none");
        assert_eq!(q["method"]["type"], "noul");

        let resp = json!({"answers": {
            "method":  {"type": "noul", "noul": 0.12},
            "state":   {"type": "noul", "noul": 0.91},
            "project": {"type": "choice", "choice": "docs-service", "confidence": 0.97}
        }});
        let w = jev_review_parse(&resp, "web-app");
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(w[0].contains("how/when") && w[1].contains("mutable current state") && w[2].contains("docs-service"));

        let good = json!({"answers": {
            "method":  {"type": "noul", "noul": 0.93},
            "state":   {"type": "noul", "noul": 0.08},
            "project": {"type": "choice", "choice": "web-app", "confidence": 0.99}
        }});
        assert!(jev_review_parse(&good, "WEB-APP").is_empty(), "case-insensitive project match");

        let q = jev_contradiction_questions(2);
        assert!(q.get("mod0").is_some() && q.get("mod1").is_some() && q.get("mod2").is_none());
        let m = jev_contradiction_parse(
            &json!({"answers": {"mod0": {"noul": 0.93}, "mod1": {"noul": 0.35}}}),
            &["a/old.md".into(), "b/other.md".into()],
        );
        assert_eq!(m.len(), 1, "{m:?}");
        assert!(m[0].contains("a/old.md") && !m[0].contains("b/other.md"));

        let unsure = json!({"answers": {"project": {"type": "choice", "choice": "docs-service", "confidence": 0.4}}});
        assert!(jev_review_parse(&unsure, "web-app").is_empty());
    }
}
