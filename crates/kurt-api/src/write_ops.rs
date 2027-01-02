use super::*;

// ---- write pipeline (POST /api/agent/write) ----

const MAX_WRITE_PATH_CHARS: usize = 512;
const MAX_WRITE_CONTENT_CHARS: usize = 250_000;
const MAX_WRITE_DESCRIPTION_CHARS: usize = 2_000;
const MAX_WRITE_TAGS: usize = 32;
const MAX_WRITE_TAG_CHARS: usize = 128;

struct WriteInput {
    safe_path: std::path::PathBuf,
    content: String,
    project: String,
    description: String,
    tags: Vec<String>,
}

fn write_err(msg: &str, code: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg, "code": code }))).into_response()
}

// validateWritePath: path under root, .md, nested layout (WHERE knowledge lives).
// Owner rule: no project-scope restriction on WHAT may be written — only WHERE.
fn validate_write_path(rel: &str, root: &std::path::Path) -> Result<std::path::PathBuf, Response> {
    if rel.trim().is_empty() || rel.chars().count() > MAX_WRITE_PATH_CHARS {
        return Err(write_err(
            "path is required and must be at most 512 characters",
            "KURT_WRITE_PATH_INVALID",
        ));
    }
    let joined = if std::path::Path::new(rel).is_absolute() {
        std::path::PathBuf::from(rel)
    } else {
        root.join(rel)
    };
    let normalized = lexical_normalize(&joined);
    let root_norm = lexical_normalize(root);
    let under = normalized.starts_with(&root_norm) && normalized != root_norm;
    let is_md = normalized
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("md"))
        .unwrap_or(false);
    if !under || !is_md {
        return Err(write_err(
            "path must be a Markdown file below the write root",
            "KURT_WRITE_PATH_INVALID",
        ));
    }
    validate_write_layout(&normalized, &root_norm)?;
    Ok(normalized)
}

/// WHERE knowledge must live: nested under write root as `<area>/.../*.md`.
/// Top-level `foo.md` is rejected. First segment must be a safe area slug.
fn validate_write_layout(path: &std::path::Path, root: &std::path::Path) -> Result<(), Response> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| write_err("path must be below the write root", "KURT_WRITE_PATH_INVALID"))?;
    let mut comps: Vec<&str> = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    if comps.len() < 2 {
        return Err(write_err(
            "knowledge path must be nested: <area>/.../<file>.md (not top-level under write root)",
            "KURT_WRITE_PATH_LAYOUT",
        ));
    }
    let area = comps.remove(0);
    let area_ok = !area.is_empty()
        && area
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
        && area
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || c == ' ');
    if !area_ok || area == "." || area == ".." {
        return Err(write_err(
            "knowledge area (first path segment) must be a safe slug under the write root",
            "KURT_WRITE_PATH_LAYOUT",
        ));
    }
    Ok(())
}

// Lexical path normalization (resolve . and ..) without touching the filesystem,
// matching Node path.resolve semantics for containment checks.
fn lexical_normalize(p: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => { out.pop(); }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn parse_write_input(body: &Value, root: &std::path::Path) -> Result<WriteInput, Response> {
    let content = body.get("content").and_then(|v| v.as_str());
    match content {
        Some(c) if !c.trim().is_empty() && c.chars().count() <= MAX_WRITE_CONTENT_CHARS => {}
        _ => return Err(write_err("content is required and must be at most 250000 characters", "KURT_WRITE_CONTENT_INVALID")),
    }
    let content = content.unwrap().to_string();
    let project = body.get("project").and_then(|v| v.as_str()).unwrap_or("");
    if project.trim().is_empty() || project.chars().count() > 200 {
        return Err(write_err("project is required", "KURT_WRITE_PROJECT_INVALID"));
    }
    let description = body.get("description").and_then(|v| v.as_str()).unwrap_or("");
    if description.chars().count() > MAX_WRITE_DESCRIPTION_CHARS {
        return Err(write_err("description must be at most 2000 characters", "KURT_WRITE_DESCRIPTION_INVALID"));
    }
    let tags_val = body.get("tags").cloned().unwrap_or(json!([]));
    let tags: Vec<String> = match tags_val.as_array() {
        Some(arr) if arr.len() <= MAX_WRITE_TAGS => {
            let mut out = Vec::new();
            for t in arr {
                match t.as_str() {
                    Some(s) if !s.trim().is_empty() && s.chars().count() <= MAX_WRITE_TAG_CHARS => out.push(s.trim().to_string()),
                    _ => return Err(write_err("tags must contain at most 32 nonempty values of at most 128 characters", "KURT_WRITE_TAGS_INVALID")),
                }
            }
            out
        }
        _ => return Err(write_err("tags must contain at most 32 nonempty values of at most 128 characters", "KURT_WRITE_TAGS_INVALID")),
    };
    let rel = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let safe_path = validate_write_path(rel, root)?;
    Ok(WriteInput { safe_path, content, project: String::new(), description: description.to_string(), tags })
        .map(|mut wi| { wi.project = project.to_string(); wi })
}

// Safe atomic write: create parent dirs (0750), reject symlink parents, write a
// temp file (O_EXCL|O_NOFOLLOW, 0640), fsync, rename onto target, fsync dir.
// Reproduces the Node contract's security-relevant guarantees; the exact
// /proc/self/fd pinning is a POSIX-hardening residual (mutex-serialized writer).
pub(crate) fn atomic_write(safe_path: &std::path::Path, root: &std::path::Path, serialized: &str) -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let parent = safe_path.parent().ok_or("no parent")?;
    // create parent chain with mode 0750, rejecting symlink components
    let mut cur = root.to_path_buf();
    let rel_parent = parent.strip_prefix(root).map_err(|_| "parent outside root")?;
    for seg in rel_parent.components() {
        cur = cur.join(seg.as_os_str());
        if !cur.exists() {
            #[allow(unused_mut)]
            let mut db = std::fs::DirBuilder::new();
            #[cfg(unix)]
            db.mode(0o750);
            db.create(&cur).map_err(|e| e.to_string())?;
        }
        let md = std::fs::symlink_metadata(&cur).map_err(|e| e.to_string())?;
        if md.file_type().is_symlink() || !md.is_dir() {
            return Err("write path contains a non-directory or symbolic-link parent".into());
        }
    }
    let basename = safe_path.file_name().ok_or("no basename")?.to_string_lossy().to_string();
    let tmp = parent.join(format!(".{}.{}.tmp", basename, std::process::id()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW).mode(0o640);
        let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
        use std::io::Write;
        f.write_all(serialized.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    // reject an existing symlink at the target
    if let Ok(md) = std::fs::symlink_metadata(safe_path) {
        if md.file_type().is_symlink() || !md.is_file() {
            let _ = std::fs::remove_file(&tmp);
            return Err("write target must be a regular file".into());
        }
    }
    std::fs::rename(&tmp, safe_path).map_err(|e| { let _ = std::fs::remove_file(&tmp); e.to_string() })?;
    // fsync the directory for durability
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub(super) async fn agent_write(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    // requireAgentAdminKey
    let ctx = match require_admin(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let root = std::path::Path::new(&st.cfg.write_root);
    let input = match parse_write_input(&body, root) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let canonical_project = canonical_project_name(&st.cfg, &input.project);
    // requireProjectAccess (API-key project allowlist) — not a path-scope gate
    if !st.auth.can_access_project(&st.cfg, &ctx, &canonical_project) {
        return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
    }
    // sourcePath = relative(writeRoot, safePath) with '/' separators
    let source_path = input
        .safe_path
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    // Owner rule (2026-08-19): no project source-scope restriction on WRITE.
    // WHERE is enforced by validate_write_path/layout; WHAT (content/topic) is free.
    // Query/search may still scope by project; write only places files under write_root.
    //
    // 2026-09-01: reglen staar ved magt — skrivningen blokeres IKKE. Men den frie
    // WHERE havde en tavs konsekvens: soegning scopes til projektets registrerede
    // sti, saa en note udenfor blev indekseret og var derefter umulig at finde igen.
    // Serveren svarer nu tilbage i stedet for at tie: er stien uden for projektets
    // soegescope, faar kalderen et `warning`-felt med i det ellers uaendrede 200-svar.
    let scope_warning: Option<String> =
        match scope::resolve_scope(&st.pool, &st.cfg, &canonical_project, Vec::new()).await {
            Ok(sc) if !scope::source_path_in_scope(&sc, &source_path) => Some(format!(
                "Noten er skrevet og indekseret, men ligger uden for soegescopet for projektet \"{}\" og kan derfor IKKE findes igen af kurt_search/kurt_query. Gyldige stipraefikser for dette projekt: {}. Skriv til en af dem, eller registrer stien som projektsti.",
                canonical_project,
                sc.source_prefixes.join(", ")
            )),
            _ => None,
        };

    // dry_run (2026-09-21): kalderen kan spoerge "ville denne sti kunne findes igen?"
    // FOER noget skrives. `kurt` bruger det til at naegte at skrive en usynlig note
    // i stedet for at skrive den og advare bagefter. Svaret er 200 med samme
    // `warning`-felt som en rigtig skrivning ville have givet, og intet roeres.
    if body.get("dry_run").and_then(Value::as_bool).unwrap_or(false) {
        let mut payload = json!({ "ok": true, "dry_run": true, "path": source_path });
        if let Some(w) = scope_warning {
            // Samme advarsel, men i datid-form der passer: intet ER skrevet.
            payload["warning"] = json!(w.replacen("Noten er skrevet og indekseret, men ligger", "Noten ville ligge", 1));
        }
        return Json(payload).into_response();
    }

    // frontmatter (byte-identical to Node): JSON.stringify each field.
    let js = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let base_no_md = {
        let b = input.safe_path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        b.strip_suffix(".md").unwrap_or(&b).to_string()
    };
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let frontmatter = format!(
        "---\ntitle: {}\ntags: {}\nproject: {}\ndescription: {}\nupdated: {}\n---\n\n",
        js(&base_no_md),
        serde_json::to_string(&input.tags).unwrap_or_else(|_| "[]".into()),
        js(&canonical_project),
        js(&input.description),
        js(&today)
    );
    let serialized = format!("{frontmatter}{}", input.content);

    let document = match ingest::document_for_content(&source_path, &serialized) {
        Some(d) => d,
        None => return err(StatusCode::INTERNAL_SERVER_ERROR, "document content is empty"),
    };

    // atomic write, then ingest (index). On ingest failure Node rolls the file
    // back; here we remove a freshly-created target if indexing yields nothing.
    let existed = st_target_exists(&input.safe_path);
    if let Err(e) = atomic_write(&input.safe_path, root, &serialized) {
        log_err("agent_write atomic_write", &e);
        let code = if e.starts_with("write ") || e.contains("symbolic-link") { 400 } else { 500 };
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (status, Json(json!({ "error": e }))).into_response();
    }
    match ingest::ingest_document(&st.pool, &document).await {
        Ok(r) if r.indexed >= 1 => {
            let mut payload = json!({ "ok": true, "path": source_path, "indexed_chunks": r.indexed });
            if let Some(w) = scope_warning {
                payload["warning"] = json!(w);
            }
            Json(payload).into_response()
        }
        Ok(_) => {
            if !existed { let _ = std::fs::remove_file(&input.safe_path); }
            log_err("agent_write", &"knowledge ingestion produced no searchable chunks");
            err(StatusCode::INTERNAL_SERVER_ERROR, "knowledge ingestion produced no searchable chunks")
        }
        Err(e) => {
            if !existed { let _ = std::fs::remove_file(&input.safe_path); }
            log_err("agent_write ingest", &e);
            err(StatusCode::INTERNAL_SERVER_ERROR, &e)
        }
    }
}

// ---- delete pipeline (POST /api/agent/delete) ----
//
// Knowledge is authoritative only when its filesystem representation and its
// indexed document agree. Rename the source into a private staging name while
// the database transaction is open; if either side fails, restore the visible
// file and leave the document indexed. Chunks are removed by the document FK's
// ON DELETE CASCADE rule.
pub(super) async fn agent_delete(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(r) = require_admin(&st, &headers) { return r; }
    let root = std::path::Path::new(&st.cfg.write_root);
    let rel = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let safe_path = match validate_write_path(rel, root) {
        Ok(p) => p,
        Err(r) => return r,
    };
    match std::fs::symlink_metadata(&safe_path) {
        Ok(m) if m.file_type().is_file() && !m.file_type().is_symlink() => {}
        Ok(_) => return write_err("delete target must be a regular Markdown file", "KURT_DELETE_PATH_INVALID"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return err(StatusCode::NOT_FOUND, "Knowledge note not found"),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let source_path = safe_path
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let parent = match safe_path.parent() {
        Some(p) => p,
        None => return err(StatusCode::INTERNAL_SERVER_ERROR, "Knowledge note has no parent directory"),
    };
    let basename = match safe_path.file_name() {
        Some(p) => p.to_string_lossy(),
        None => return err(StatusCode::INTERNAL_SERVER_ERROR, "Knowledge note has no filename"),
    };
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let staged_path = parent.join(format!(".{basename}.deleting-{}-{nonce}", std::process::id()));

    let mut tx = match st.pool.begin().await {
        Ok(tx) => tx,
        Err(e) => { log_err("agent_delete begin", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not begin knowledge deletion"); }
    };
    let deleted = match sqlx::query("DELETE FROM agent_knowledge.documents WHERE source_path = $1")
        .bind(&source_path)
        .execute(&mut *tx)
        .await
    {
        Ok(result) => result.rows_affected(),
        Err(e) => { log_err("agent_delete index", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not delete indexed knowledge"); }
    };
    if let Err(e) = std::fs::rename(&safe_path, &staged_path) {
        log_err("agent_delete stage", &e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not stage knowledge note for deletion");
    }
    if let Err(e) = tx.commit().await {
        let _ = std::fs::rename(&staged_path, &safe_path);
        log_err("agent_delete commit", &e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Could not commit knowledge deletion");
    }
    if let Err(e) = std::fs::remove_file(&staged_path) {
        log_err("agent_delete unlink", &e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, "Knowledge index deleted, but staged file cleanup failed");
    }
    Json(json!({ "ok": true, "path": source_path, "indexed_documents_deleted": deleted })).into_response()
}

fn st_target_exists(p: &std::path::Path) -> bool {
    std::fs::symlink_metadata(p).map(|m| m.is_file()).unwrap_or(false)
}



pub(super) async fn knowledge_stats(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_admin(&st, &headers) { return r; }
    let doc = match sqlx::query(
        "SELECT COUNT(*) AS doc_count, COALESCE(SUM(char_count),0) AS total_chars,
                COUNT(DISTINCT category) AS category_count, COUNT(DISTINCT language) AS language_count,
                MAX(updated_at) AS last_updated FROM agent_knowledge.documents")
        .fetch_one(&st.pool).await {
        Ok(r) => r, Err(e) => { log_err("stats doc", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); }
    };
    let chunk = match sqlx::query(
        "SELECT COUNT(*) AS chunk_count, COUNT(*) FILTER (WHERE embedding IS NOT NULL) AS embedded_count,
                COUNT(*) FILTER (WHERE tsv IS NOT NULL) AS indexed_count FROM agent_knowledge.chunks")
        .fetch_one(&st.pool).await {
        Ok(r) => r, Err(e) => { log_err("stats chunk", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); }
    };
    let cats = sqlx::query("SELECT category, COUNT(*) AS cnt, SUM(char_count) AS chars FROM agent_knowledge.documents GROUP BY category ORDER BY cnt DESC").fetch_all(&st.pool).await.unwrap_or_default();
    let langs = sqlx::query("SELECT language, COUNT(*) AS cnt FROM agent_knowledge.documents GROUP BY language ORDER BY cnt DESC").fetch_all(&st.pool).await.unwrap_or_default();
    let tags = sqlx::query("SELECT tag, COUNT(*) AS cnt FROM (SELECT jsonb_array_elements_text(tags) AS tag FROM agent_knowledge.documents) t GROUP BY tag ORDER BY cnt DESC LIMIT 20").fetch_all(&st.pool).await.unwrap_or_default();
    let mut obj = pg_row_to_json(&doc);
    if let Value::Object(m) = &mut obj {
        if let Value::Object(cm) = pg_row_to_json(&chunk) { for (k,v) in cm { m.insert(k,v); } }
        m.insert("categories".into(), Value::Array(rows_to_json(&cats)));
        m.insert("languages".into(), Value::Array(rows_to_json(&langs)));
        m.insert("top_tags".into(), Value::Array(rows_to_json(&tags)));
        // Fase 4: auto-ingest-status (enabled/interval/running/runs/skipped/last_run).
        m.insert("auto_ingest".into(), st.ingest_status.to_json());
    }
    Json(obj).into_response()
}

// POST /api/agent/crawl — admin-gated; crawl accessible project paths (port of
// server.js crawlAllProjects + crawlProject). agent_projects.id is UUID.
pub(super) async fn crawl_route(State(st): State<AppState>, headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    if let Err(r) = require_admin(&st, &headers) { return r; }
    let changed_only = body
        .as_ref()
        .and_then(|b| b.0.get("changed_only").and_then(|v| v.as_bool()))
        .unwrap_or(true);
    match crawl_all_projects(&st, changed_only).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => { log_err("crawl", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e) }
    }
}

async fn crawl_all_projects(st: &AppState, changed_only: bool) -> Result<Value, String> {
    let rows = sqlx::query("SELECT * FROM agent_projects ORDER BY last_crawled_at ASC NULLS FIRST")
        .fetch_all(&st.pool).await.map_err(|e| e.to_string())?;
    let (mut updated, mut skipped, mut errors) = (0i64, 0i64, 0i64);
    let mut details: Vec<Value> = vec![];
    for row in &rows {
        let name: String = row.try_get("name").unwrap_or_default();
        match crawl_project(st, row, changed_only).await {
            Ok(r) => {
                if r.get("updated").and_then(|v| v.as_bool()).unwrap_or(false) { updated += 1; } else { skipped += 1; }
                let mut d = r; d["name"] = json!(name); details.push(d);
            }
            Err(e) => { errors += 1; details.push(json!({ "name": name, "error": e })); }
        }
    }
    Ok(json!({ "updated": updated, "skipped": skipped, "errors": errors, "details": details }))
}

async fn crawl_project(st: &AppState, row: &sqlx::postgres::PgRow, changed_only: bool) -> Result<Value, String> {
    use std::path::Path;
    let id: uuid::Uuid = row.try_get("id").map_err(|e| e.to_string())?;
    let proj_path: Option<String> = row.try_get("path").ok();
    let proj_path = proj_path.unwrap_or_default();
    if proj_path.is_empty() || proj_path.starts_with('(') || !Path::new(&proj_path).exists() {
        return Ok(json!({ "skipped": true, "reason": "path not accessible" }));
    }
    let since_ms: f64 = if changed_only {
        row.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_crawled_at").ok().flatten()
            .map(|t| t.timestamp_millis() as f64).unwrap_or(0.0)
    } else { 0.0 };
    let priority = ["CLAUDE.md","AGENTS.md","README.md","PLAN.md","STATUS.md","APPS_STATUS.md"];
    let mtime_ms = |p: &Path| -> f64 {
        std::fs::metadata(p).and_then(|m| m.modified()).ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as f64).unwrap_or(0.0)
    };
    let mut found: Vec<std::path::PathBuf> = vec![];
    for f in priority {
        let full = Path::new(&proj_path).join(f);
        if full.exists() && mtime_ms(&full) > since_ms { found.push(full); }
    }
    // walk depth<=2, cap 10
    fn walk(dir: &Path, depth: u32, since: f64, found: &mut Vec<std::path::PathBuf>, mtime_ms: &dyn Fn(&Path) -> f64) {
        if depth > 2 || found.len() >= 10 { return; }
        let entries = match std::fs::read_dir(dir) { Ok(e) => e, Err(_) => return };
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "node_modules" { continue; }
            let full = ent.path();
            if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) { walk(&full, depth + 1, since, found, mtime_ms); continue; }
            if !name.ends_with(".md") || found.contains(&full) || found.len() >= 10 { continue; }
            if mtime_ms(&full) > since { found.push(full); }
        }
    }
    walk(Path::new(&proj_path), 0, since_ms, &mut found, &mtime_ms);
    if found.is_empty() {
        return Ok(json!({ "skipped": true, "reason": if changed_only { "no changed files since last crawl" } else { "no .md files found" } }));
    }
    let mut context = String::new();
    for f in &found {
        let chunk = crate::mdindex::read_chunk_pub(f, 3000);
        if !chunk.is_empty() {
            let base = f.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            context.push_str(&format!("\n\n--- {base} ---\n{chunk}"));
        }
        if context.len() > 12000 { break; }
    }
    let prompt = "Based on these project files, extract the following as JSON:\n{\n  \"description\": \"1-2 sentence project summary\",\n  \"stack\": \"tech stack (short)\",\n  \"status\": \"active|idle|new|completed\",\n  \"notes\": \"key facts, current state, what it does\"\n}\nReturn ONLY the JSON object, no markdown.";
    let raw = call_deepseek(st, prompt, &context).await.map_err(|e| format!("DeepSeek parse error: {e}"))?;
    let extracted: Value = match raw.find('{').and_then(|s| raw.rfind('}').map(|e| &raw[s..=e])) {
        Some(js) => serde_json::from_str(js).map_err(|e| format!("DeepSeek parse error: {e}"))?,
        None => return Ok(json!({ "skipped": true, "reason": "no JSON extracted" })),
    };
    let mut sets: Vec<String> = vec![];
    let mut binds: Vec<String> = vec![];
    let mut idx = 2;
    for (col, key, guard) in [("description","description",false),("stack","stack",true),("status","status",false),("notes","notes",false)] {
        if let Some(v) = extracted.get(key).and_then(|x| x.as_str()) {
            if !v.is_empty() && !(guard && v == "?") { sets.push(format!("{col}=${idx}")); binds.push(v.to_string()); idx += 1; }
        }
    }
    if !sets.is_empty() {
        let sql = format!("UPDATE agent_projects SET {},updated_at=NOW() WHERE id=$1", sets.join(","));
        let mut q = sqlx::query(&sql).bind(id);
        for b in &binds { q = q.bind(b); }
        q.execute(&st.pool).await.map_err(|e| e.to_string())?;
    }
    sqlx::query("UPDATE agent_projects SET last_crawled_at=NOW() WHERE id=$1").bind(id).execute(&st.pool).await.map_err(|e| e.to_string())?;
    Ok(json!({ "updated": true, "files": found.len(), "extracted": extracted }))
}

// POST /api/agent/knowledge/ingest — admin-gated re-crawl of the ingest roots into
// agent_knowledge (chunk + tsvector). Functional port of ingest.js ingestAll.
pub(super) async fn knowledge_ingest_route(State(st): State<AppState>, headers: HeaderMap, body: Option<Json<Value>>) -> Response {
    if let Err(r) = require_admin(&st, &headers) { return r; }
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let dry_run = b.get("dryRun").and_then(|v| v.as_bool()).unwrap_or(false);
    let changed_only = b.get("changedOnly").or_else(|| b.get("changed_only"))
        .and_then(|v| v.as_bool()).unwrap_or(false);
    let prune_orphans = b.get("prune_orphans").or_else(|| b.get("pruneOrphans"))
        .and_then(|v| v.as_bool()).unwrap_or(true);
    let force_prune = b.get("force_prune").or_else(|| b.get("forcePrune"))
        .and_then(|v| v.as_bool()).unwrap_or(false);
    // Fase 4 overlap-guard: manuel ingest VENTER paa et evt. koerende
    // auto-ingest-tick (auto skipper omvendt sit tick ved try_lock-fejl).
    let _guard = st.ingest_lock.lock().await;
    let res = {
        // RAII-guard: running-flaget nulstilles ogsaa hvis ingest panikker.
        let _running = st.ingest_status.begin();
        run_knowledge_ingest(&st, dry_run, changed_only, prune_orphans, force_prune).await
    };
    st.ingest_status.record("manual", &res);
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => { log_err("knowledge_ingest", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e) }
    }
}

// Selve ingest-koerslen, delt mellem den manuelle route og auto-ingest-tasken.
// Kald ALTID med ingest_lock holdt. Funktionel port af ingest.js ingestAll
// (samme logik; fs-walk/read/hash flyttet til spawn_blocking-batches).
pub(crate) async fn run_knowledge_ingest(
    st: &AppState,
    dry_run: bool,
    changed_only: bool,
    prune_orphans: bool,
    force_prune: bool,
) -> Result<Value, String> {
    // changedOnly (ingest.js line ~72): load source_path→content_hash once and skip
    // unchanged files before chunking, so a routine re-ingest is cheap.
    let existing_hashes: Option<HashMap<String, String>> = if changed_only {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT source_path, content_hash FROM agent_knowledge.documents WHERE content_hash IS NOT NULL",
        ).fetch_all(&st.pool).await.map_err(|e| {
            log_err("knowledge_ingest", &e);
            "failed to load existing content hashes".to_string()
        })?;
        Some(rows.into_iter().collect())
    } else { None };
    // fs-walk + read + sha1-hash er blokerende CPU/IO-arbejde og maa ikke koere
    // direkte paa tokio-runtimen (auto-ingest-tasken deler worker-traade med
    // request-handlers). Walk og read/hash koerer derfor i spawn_blocking; kun
    // DB-ingesten (allerede async) bliver paa runtimen. Batches a 200 filer
    // holder hukommelsen bunden ved fuld ingest (28k+ dokumenter).
    let existing_hashes = std::sync::Arc::new(existing_hashes);
    let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    let (mut scanned, mut ingested, mut skipped) = (0i64, 0i64, 0i64);
    for root in st.cfg.ingest_roots.clone() {
        let walk_root = root.root.clone();
        let files = tokio::task::spawn_blocking(move || mdindex::collect_ingest_md(&walk_root))
            .await
            .map_err(|e| { log_err("knowledge_ingest walk", &e); "ingest walk task failed".to_string() })?;
        for batch in files.chunks(200) {
            let batch: Vec<String> = batch.to_vec();
            let root = root.clone();
            let existing = existing_hashes.clone();
            let (b_scanned, b_skipped, b_seen, docs) = tokio::task::spawn_blocking(move || {
                let (mut scanned, mut skipped) = (0i64, 0i64);
                let mut seen: Vec<String> = Vec::with_capacity(batch.len());
                let mut docs: Vec<ingest::Document> = Vec::new();
                for file in &batch {
                    scanned += 1;
                    let content = match std::fs::read_to_string(file) { Ok(c) => c, Err(_) => { skipped += 1; continue } };
                    let source_path = if root.source_prefix.is_empty() {
                        file.replacen(&format!("{}/", root.root.trim_end_matches('/')), "", 1)
                    } else {
                        format!("{}/{}", root.source_prefix, file.replacen(&format!("{}/", root.root.trim_end_matches('/')), "", 1))
                    };
                    let doc = match ingest::document_for_content(&source_path, &content) { Some(d) => d, None => { skipped += 1; continue } };
                    // Record every valid on-disk path BEFORE changed_only hash skip
                    // so orphan pruning never deletes unchanged documents.
                    seen.push(doc.source_path.clone());
                    if let Some(existing) = existing.as_ref() {
                        if existing.get(&doc.source_path) == Some(&doc.content_hash) { skipped += 1; continue; }
                    }
                    docs.push(doc);
                }
                (scanned, skipped, seen, docs)
            })
            .await
            .map_err(|e| { log_err("knowledge_ingest read", &e); "ingest read task failed".to_string() })?;
            scanned += b_scanned;
            skipped += b_skipped;
            for sp in b_seen {
                seen_paths.insert(sp);
            }
            for doc in docs {
                if dry_run { ingested += 1; continue; }
                match ingest::ingest_document(&st.pool, &doc).await {
                    Ok(_) => ingested += 1,
                    Err(e) => { log_err("knowledge_ingest", &e); skipped += 1; }
                }
            }
        }
    }
    let prune = if prune_orphans {
        crate::ingest_prune::prune_orphan_documents(
            &st.pool,
            &st.cfg.ingest_roots,
            &seen_paths,
            dry_run,
            force_prune,
        )
        .await?
    } else {
        crate::ingest_prune::PruneReport {
            orphans_detected: 0,
            pruned: 0,
            skipped_reason: Some("disabled".to_string()),
        }
    };
    Ok(json!({
        "ok": true,
        "scanned": scanned,
        "ingested": ingested,
        "skipped": skipped,
        "orphans_detected": prune.orphans_detected,
        "pruned": prune.pruned,
        "prune_skipped_reason": prune.skipped_reason,
        "dry_run": dry_run,
        "changed_only": changed_only
    }))
}

