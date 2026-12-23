use super::*;

// ---- write helpers (port of md-indexer/index.js slugify/ensureWithin/… ) ----

pub(super) fn slugify(input: &str) -> String {
    let lower = input.to_lowercase();
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    let sliced: String = trimmed.chars().take(80).collect();
    let sliced = sliced.trim_matches('-').to_string();
    if sliced.is_empty() { "note".to_string() } else { sliced }
}

// path.resolve semantics: return canonicalized-ish absolute path contained in root.
pub(super) fn ensure_within(root_dir: &str, target: &Path) -> Option<PathBuf> {
    let root_abs = Path::new(root_dir);
    // normalize target by resolving . and .. lexically
    let full = normalize_abs(target);
    let root_norm = normalize_abs(root_abs);
    if full == root_norm {
        return Some(full);
    }
    if full.starts_with(&root_norm) {
        return Some(full);
    }
    None
}

fn normalize_abs(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::ParentDir => { out.pop(); }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_project_docs_dir(root_dir: &str, project: &str) -> PathBuf {
    let root_abs = Path::new(root_dir);
    let safe_project: String = project
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_' || *c == '-')
        .collect();
    if !safe_project.is_empty() {
        let candidate = root_abs.join(&safe_project).join("docs");
        if ensure_within(root_dir, &candidate).is_some() {
            return candidate;
        }
    }
    root_abs.join("docs")
}

pub(super) fn extract_frontmatter_block(text: &str) -> (String, String) {
    if !text.starts_with("---") {
        return (String::new(), text.to_string());
    }
    if let Some(end) = text.find("\n---") {
        let fm = text[..end + 4].to_string();
        let rest = text[end + 4..].trim_start().to_string();
        (fm, rest)
    } else {
        (String::new(), text.to_string())
    }
}

fn build_template(
    title: &str,
    tags: &Value,
    category: Option<&str>,
    language: Option<&str>,
    source: Option<&str>,
    body: &str,
    created_at: &str,
) -> String {
    let tag_list: Vec<String> = match tags {
        Value::Array(a) => a.iter().filter_map(|v| v.as_str()).map(|s| s.to_string()).collect(),
        Value::String(s) => s.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
        _ => vec![],
    };
    let lang = language
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| detect_language(&format!("{title} {body}")).to_string());
    let created = if created_at.is_empty() {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    } else {
        created_at.to_string()
    };
    let cat = category.filter(|s| !s.is_empty()).unwrap_or("general");
    let src = source.filter(|s| !s.is_empty()).unwrap_or("ai");
    let esc = |s: &str| s.replace('"', "\\\"");
    let tags_joined = tag_list.iter().map(|t| format!("\"{}\"", esc(t))).collect::<Vec<_>>().join(", ");
    format!(
        "---\ntitle: \"{}\"\ntags: [{}]\ncategory: {}\nlanguage: {}\ncreated_at: {}\nupdated_at: {}\nsource: {}\n---\n\n{}\n",
        esc(title), tags_joined, cat, lang, created, created, src, body.trim()
    )
}

// ---- write handlers (POST /md-index/api/create|update|delete) ----

pub async fn create(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(e) = md_gate(&st, &headers, "POST", "/api/create") { return e; }
    let root_abs = st.md.write_root.clone();
    let g = |k: &str| body.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    let title = g("title");
    let body_text = g("body");
    if title.is_none() && body_text.is_none() {
        return err(StatusCode::BAD_REQUEST, "Missing title/body");
    }
    let project = g("project").unwrap_or_default();
    let docs_dir = resolve_project_docs_dir(&root_abs, &project);
    let safe_docs = match ensure_within(&root_abs, &docs_dir) {
        Some(p) => p,
        None => return err(StatusCode::BAD_REQUEST, "Invalid project dir"),
    };
    let _ = fs::create_dir_all(&safe_docs);

    let target_path: PathBuf;
    if let Some(preferred) = g("path") {
        let rel = preferred.strip_prefix('/').unwrap_or(&preferred).to_string();
        if rel.contains("..") { return err(StatusCode::BAD_REQUEST, "Invalid path"); }
        let full = Path::new(&root_abs).join(&rel);
        match ensure_within(&root_abs, &full) {
            None => return err(StatusCode::BAD_REQUEST, "Invalid path"),
            Some(f) => {
                target_path = if f.to_string_lossy().to_lowercase().ends_with(".md") {
                    f
                } else {
                    PathBuf::from(format!("{}.md", f.to_string_lossy()))
                };
            }
        }
    } else {
        let base = slugify(&g("filename").unwrap_or_else(|| title.clone().unwrap_or_else(|| "note".into())));
        let mut name = format!("{base}.md");
        let mut full = safe_docs.join(&name);
        let mut i = 1;
        while full.exists() {
            name = format!("{base}-{i}.md");
            full = safe_docs.join(&name);
            i += 1;
        }
        target_path = full;
    }

    let content = build_template(
        &title.clone().unwrap_or_else(|| g("filename").unwrap_or_else(|| "Note".into())),
        body.get("tags").unwrap_or(&Value::Null),
        g("category").as_deref(),
        g("language").as_deref(),
        g("source").as_deref(),
        &body_text.unwrap_or_default(),
        "",
    );
    match fs::write(&target_path, content) {
        Ok(_) => {
            let root_prefix = format!("{}/", normalize_abs(Path::new(&root_abs)).to_string_lossy());
            let rel = normalize_abs(&target_path).to_string_lossy().replacen(&root_prefix, "", 1);
            Json(json!({ "ok": true, "path": rel })).into_response()
        }
        Err(e) => { log_err("md_create", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()) }
    }
}

pub async fn update(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(e) = md_gate(&st, &headers, "POST", "/api/update") { return e; }
    let root_abs = st.md.write_root.clone();
    let rel = body.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if rel.is_empty() || rel.contains("..") { return err(StatusCode::BAD_REQUEST, "Invalid path"); }
    let rel_clean = rel.strip_prefix('/').unwrap_or(&rel);
    let full = Path::new(&root_abs).join(rel_clean);
    let full = match ensure_within(&root_abs, &full) {
        Some(f) => f,
        None => return err(StatusCode::BAD_REQUEST, "Invalid path"),
    };
    if !full.exists() { return err(StatusCode::NOT_FOUND, "File not found"); }
    let content = body.get("content").and_then(|v| v.as_str());
    let body_text = body.get("body").and_then(|v| v.as_str());
    let append = body.get("append").and_then(|v| v.as_bool()).unwrap_or(false);
    let res = if let Some(c) = content {
        fs::write(&full, c)
    } else if let Some(b) = body_text {
        match fs::read_to_string(&full) {
            Ok(existing) => {
                if append {
                    fs::write(&full, format!("{}\n\n{}\n", existing.trim_end(), b.trim()))
                } else {
                    let (fm, _) = extract_frontmatter_block(&existing);
                    let updated = if !fm.is_empty() {
                        format!("{}\n\n{}\n", fm, b.trim())
                    } else {
                        format!("{}\n", b.trim())
                    };
                    fs::write(&full, updated)
                }
            }
            Err(e) => Err(e),
        }
    } else {
        return err(StatusCode::BAD_REQUEST, "Missing content/body");
    };
    match res {
        Ok(_) => Json(json!({ "ok": true, "path": rel })).into_response(),
        Err(e) => { log_err("md_update", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()) }
    }
}

pub async fn delete(State(st): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(e) = md_gate(&st, &headers, "POST", "/api/delete") { return e; }
    let root_abs = st.md.write_root.clone();
    let rel = body.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if rel.is_empty() || rel.contains("..") { return err(StatusCode::BAD_REQUEST, "Invalid path"); }
    let rel_clean = rel.strip_prefix('/').unwrap_or(&rel);
    let full = Path::new(&root_abs).join(rel_clean);
    let full = match ensure_within(&root_abs, &full) {
        Some(f) => f,
        None => return err(StatusCode::BAD_REQUEST, "Invalid path"),
    };
    match fs::remove_file(&full) {
        Ok(_) => Json(json!({ "ok": true, "path": rel })).into_response(),
        Err(e) => { log_err("md_delete", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()) }
    }
}


// Public wrapper used by crawl/ingest in write_ops.rs.
pub fn read_chunk_pub(path: &Path, max_bytes: usize) -> String {
    safe_read_chunk(path, max_bytes)
}

// ---- shared listing/ingest walk skip rules ----

// Absolute path prefixes excluded from listing and ingest: full repo clones/
// worktrees that would otherwise flood results with duplicate docs.
//
// Config-driven via KURT_INGEST_SKIP_ABS (comma-separated absolute paths).
// Empty by default so no environment-specific clone paths are hardcoded.
const INGEST_SKIP_ABS_DEFAULT: &[&str] = &[];

// Split the env value; trailing slashes are trimmed so "/srv/x/" == "/srv/x".
pub(super) fn parse_skip_abs(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn ingest_skip_abs() -> &'static [String] {
    static V: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        let parsed = parse_skip_abs(&env_str("KURT_INGEST_SKIP_ABS"));
        if parsed.is_empty() {
            INGEST_SKIP_ABS_DEFAULT.iter().map(|s| s.to_string()).collect()
        } else {
            parsed
        }
    })
}

// Path fragments skipped wherever they occur under any listing or ingest root.
const INGEST_SKIP_FRAGMENTS: &[&str] = &[
    "/node_modules",
    "/coverage",
    "/backups",
    "/.claude/worktrees",
];

pub(super) fn is_ingest_skip_dir(dir_norm: &str) -> bool {
    if is_skip_dir(dir_norm) { return true; }
    if ingest_skip_abs().iter().any(|s| dir_norm == s.as_str() || dir_norm.starts_with(&format!("{s}/"))) {
        return true;
    }
    INGEST_SKIP_FRAGMENTS.iter().any(|f| dir_norm.contains(f))
}

// Walk a root for .md files (full paths), skipping dotfiles plus the
// SKIP_DIRS / ingest_skip_abs() / INGEST_SKIP_FRAGMENTS rules above.
pub fn collect_ingest_md(root: &str) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![PathBuf::from(root)];
    while let Some(dir) = stack.pop() {
        let dir_norm = dir.to_string_lossy().to_string();
        if is_ingest_skip_dir(&dir_norm) { continue; }
        let entries = match fs::read_dir(&dir) { Ok(e) => e, Err(_) => continue };
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.') { continue; }
            let full = ent.path();
            let is_dir = ent.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                stack.push(full);
            } else if name.to_lowercase().ends_with(".md") {
                out.push(full.to_string_lossy().to_string());
            }
        }
    }
    out
}
