// Agent API endpoints: projects (POST), live-status (GET/POST), sessions
// (start/end/GET). Faithful port of deployed api/agent.js (source of truth =
// the running container, ~200 LOC ahead of git). Drop-in: same paths, status
// codes, error JSON, response shapes.

use crate::config::canonical_project_name;
use crate::{call_deepseek, err, log_err, pg_row_to_json, require_key, rows_to_json, AppState};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::HashMap;
use uuid::Uuid;

// Project access check mirroring requireProjectAccess/canAccessProject.
fn project_access(st: &AppState, ctx: &crate::auth::AgentContext, project: &str) -> bool {
    st.auth.can_access_project(&st.cfg, ctx, project)
}

fn s(body: &Value, key: &str) -> String {
    body.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}
fn opt_s(body: &Value, key: &str) -> Option<String> {
    match body.get(key) {
        Some(Value::String(v)) => Some(v.clone()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}
fn arr(body: &Value, key: &str) -> Vec<String> {
    body.get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default()
}

// ── upsert_project (port of upsertProject) ──────────────────────────────────
#[allow(clippy::too_many_arguments)]
pub async fn upsert_project(st: &AppState, input: &Value, update_metadata: bool) -> Result<Uuid, String> {
    let raw_name = s(input, "name");
    let raw_name = raw_name.trim().to_string();
    let name = canonical_project_name(&st.cfg, &raw_name);
    let can_update = update_metadata && raw_name == name;

    let (description, mut proj_path, tags, repo_url, host, stack, notes,
         reusable_modules, public_urls, last_commit, remote_url);
    if can_update {
        description = s(input, "description");
        proj_path = s(input, "path");
        tags = arr(input, "tags");
        repo_url = s(input, "repo_url");
        host = s(input, "host");
        stack = s(input, "stack");
        notes = s(input, "notes");
        reusable_modules = arr(input, "reusable_modules");
        public_urls = arr(input, "public_urls");
        last_commit = opt_s(input, "last_commit");
        remote_url = s(input, "remote_url");
    } else {
        description = String::new(); proj_path = String::new(); tags = vec![]; repo_url = String::new();
        host = String::new(); stack = String::new(); notes = String::new(); reusable_modules = vec![];
        public_urls = vec![]; last_commit = None; remote_url = String::new();
    }
    let status = { let v = s(input, "status"); if v.is_empty() { "active".to_string() } else { v } };

    let mut normalized_path = proj_path.trim().to_string();
    if !normalized_path.is_empty() {
        // sourceScopeForPath throws if the path is not under an ingest root.
        crate::scope::source_scope_for_path(&st.cfg, &normalized_path).map_err(|e| e.message)?;
        normalized_path = std::fs::canonicalize(&normalized_path)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| normalized_path.clone());
        let owner = sqlx::query("SELECT name FROM agent_projects WHERE path=$1 AND name<>$2 LIMIT 1")
            .bind(&normalized_path).bind(&name)
            .fetch_optional(&st.pool).await.map_err(|e| e.to_string())?;
        if owner.is_some() {
            return Err("project path is already registered".into());
        }
    }
    let existing = sqlx::query("SELECT id, path FROM agent_projects WHERE name=$1")
        .bind(&name)
        .fetch_optional(&st.pool).await.map_err(|e| e.to_string())?;
    if let Some(ref exrow) = existing {
        let expath: Option<String> = exrow.try_get("path").ok().flatten();
        if !normalized_path.is_empty() {
            if let Some(ep) = expath {
                if !ep.is_empty() {
                    let epr = std::fs::canonicalize(&ep).map(|p| p.to_string_lossy().to_string()).unwrap_or(ep);
                    if epr != normalized_path {
                        return Err("project path is immutable".into());
                    }
                }
            }
        }
    }
    proj_path = normalized_path;
    let desc_final = if !description.is_empty() { description.clone() } else if !notes.is_empty() { notes.clone() } else { String::new() };
    let repo_final = if !repo_url.is_empty() { repo_url.clone() } else { remote_url.clone() };
    let notes_final = if !notes.is_empty() { notes.clone() } else { description.clone() };
    let remote_final = if !remote_url.is_empty() { remote_url.clone() } else { repo_url.clone() };

    if let Some(exrow) = existing {
        let id: Uuid = exrow.get("id");
        sqlx::query(
            r#"UPDATE agent_projects SET
                description = CASE WHEN $2 != '' THEN $2 ELSE description END,
                path        = CASE WHEN $3 != '' THEN $3 ELSE path END,
                tags        = CASE WHEN array_length($4::text[], 1) > 0 THEN $4 ELSE tags END,
                repo_url    = CASE WHEN $5 != '' THEN $5 ELSE repo_url END,
                host        = CASE WHEN $6 != '' THEN $6 ELSE host END,
                stack       = CASE WHEN $7 != '' THEN $7 ELSE stack END,
                status      = CASE WHEN $8 != '' THEN $8 ELSE status END,
                notes       = CASE WHEN $9 != '' THEN $9 ELSE notes END,
                reusable_modules = CASE WHEN array_length($10::text[], 1) > 0 THEN $10 ELSE reusable_modules END,
                public_urls      = CASE WHEN array_length($11::text[], 1) > 0 THEN $11 ELSE public_urls END,
                last_commit = COALESCE($12::date, last_commit),
                remote_url  = CASE WHEN $13 != '' THEN $13 ELSE remote_url END,
                updated_at  = NOW()
               WHERE name=$1"#,
        )
        .bind(&name).bind(&desc_final).bind(&proj_path).bind(&tags).bind(&repo_final)
        .bind(&host).bind(&stack).bind(&status).bind(&notes_final).bind(&reusable_modules)
        .bind(&public_urls).bind(&last_commit).bind(&remote_final)
        .execute(&st.pool).await.map_err(|e| e.to_string())?;
        return Ok(id);
    }
    let row = sqlx::query(
        r#"INSERT INTO agent_projects (name,description,path,tags,repo_url,host,stack,status,notes,reusable_modules,public_urls,last_commit,remote_url)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12::date,$13) RETURNING id"#,
    )
    .bind(&name).bind(&desc_final).bind(&proj_path).bind(&tags).bind(&repo_final)
    .bind(&host).bind(&stack).bind(&status).bind(&notes_final).bind(&reusable_modules)
    .bind(&public_urls).bind(&last_commit).bind(&remote_final)
    .fetch_one(&st.pool).await.map_err(|e| e.to_string())?;
    Ok(row.get("id"))
}

async fn ensure_live_status_table(st: &AppState) -> Result<(), String> {
    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS agent_project_live_status (
            project_id uuid PRIMARY KEY REFERENCES agent_projects(id) ON DELETE CASCADE,
            project_name text NOT NULL, status text NOT NULL DEFAULT 'active',
            phase text NOT NULL DEFAULT '', summary text NOT NULL DEFAULT '',
            current_task text NOT NULL DEFAULT '', next_action text NOT NULL DEFAULT '',
            blockers text NOT NULL DEFAULT '', risk text NOT NULL DEFAULT '',
            environment text NOT NULL DEFAULT '', updated_by text NOT NULL DEFAULT '',
            updated_at timestamptz NOT NULL DEFAULT now())"#,
    ).execute(&st.pool).await.map_err(|e| e.to_string())?;
    sqlx::query("CREATE INDEX IF NOT EXISTS agent_project_live_status_updated_idx ON agent_project_live_status (updated_at DESC)")
        .execute(&st.pool).await.map_err(|e| e.to_string())?;
    Ok(())
}

// COALESCE semantics: a present key -> its string; absent -> NULL (keep existing).
fn coalesce_val(input: &Value, key: &str) -> Option<String> {
    if input.get(key).is_some() {
        Some(match input.get(key).unwrap() {
            Value::Null => String::new(),
            Value::String(v) => v.clone(),
            other => other.to_string(),
        })
    } else {
        None
    }
}

pub async fn upsert_live_status(st: &AppState, input: &Value) -> Result<Value, String> {
    ensure_live_status_table(st).await?;
    let project_name = canonical_project_name(
        &st.cfg,
        &{
            let p = s(input, "project");
            if !p.is_empty() { p } else { let n = s(input, "name"); if !n.is_empty() { n } else { s(input, "project_name") } }
        },
    );
    let mut project_id: Option<Uuid> = input.get("project_id").and_then(|v| v.as_str()).and_then(|s| Uuid::parse_str(s).ok());
    let resolved_name;
    if let Some(pid) = project_id {
        let found = sqlx::query("SELECT name FROM agent_projects WHERE id=$1").bind(pid)
            .fetch_optional(&st.pool).await.map_err(|e| e.to_string())?;
        match found { Some(r) => resolved_name = r.get::<String, _>("name"), None => return Err("project_id not found".into()) }
    } else if !project_name.is_empty() {
        let sub = json!({ "name": project_name, "description": input.get("project_description").and_then(|v| v.as_str()).or_else(|| input.get("summary").and_then(|v| v.as_str())).unwrap_or(""), "path": s(input, "project_path"), "tags": input.get("tags").cloned().unwrap_or(json!([])) });
        project_id = Some(upsert_project(st, &sub, false).await?);
        resolved_name = project_name.clone();
    } else {
        return Err("project or project_id required".into());
    }
    let pid = project_id.unwrap();
    let row = sqlx::query(
        r#"INSERT INTO agent_project_live_status (project_id, project_name, status, phase, summary, current_task, next_action, blockers, risk, environment, updated_by)
           VALUES ($1,$2,COALESCE($3,'active'),COALESCE($4,''),COALESCE($5,''),COALESCE($6,''),COALESCE($7,''),COALESCE($8,''),COALESCE($9,''),COALESCE($10,''),COALESCE($11,''))
           ON CONFLICT (project_id) DO UPDATE SET
             project_name=EXCLUDED.project_name,
             status=COALESCE($3,agent_project_live_status.status),
             phase=COALESCE($4,agent_project_live_status.phase),
             summary=COALESCE($5,agent_project_live_status.summary),
             current_task=COALESCE($6,agent_project_live_status.current_task),
             next_action=COALESCE($7,agent_project_live_status.next_action),
             blockers=COALESCE($8,agent_project_live_status.blockers),
             risk=COALESCE($9,agent_project_live_status.risk),
             environment=COALESCE($10,agent_project_live_status.environment),
             updated_by=COALESCE($11,agent_project_live_status.updated_by),
             updated_at=NOW()
           RETURNING *"#,
    )
    .bind(pid).bind(&resolved_name)
    .bind(coalesce_val(input, "status")).bind(coalesce_val(input, "phase")).bind(coalesce_val(input, "summary"))
    .bind(coalesce_val(input, "current_task")).bind(coalesce_val(input, "next_action")).bind(coalesce_val(input, "blockers"))
    .bind(coalesce_val(input, "risk")).bind(coalesce_val(input, "environment")).bind(coalesce_val(input, "updated_by"))
    .fetch_one(&st.pool).await.map_err(|e| e.to_string())?;
    Ok(pg_row_to_json(&row))
}

// ── Handlers ────────────────────────────────────────────────────────────────

pub async fn projects_post(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(r) = crate::require_admin(&st, &headers) { return r; }
    let name = s(&body, "name");
    if name.is_empty() { return err(StatusCode::BAD_REQUEST, "name required"); }
    match upsert_project(&st, &body, true).await {
        Ok(id) => {
            crate::scope::invalidate_project_cache();
            if body.get("mark_crawled").and_then(|v| v.as_bool()).unwrap_or(false) {
                let _ = sqlx::query("UPDATE agent_projects SET last_crawled_at=NOW() WHERE id=$1").bind(id).execute(&st.pool).await;
            }
            Json(json!({ "ok": true, "id": id.to_string() })).into_response()
        }
        Err(e) => { log_err("projects_post", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e) }
    }
}

pub async fn live_status_get(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let ctx = match require_key(&st, &headers) { Ok(c) => c, Err(r) => return r };
    if let Err(e) = ensure_live_status_table(&st).await { log_err("live_status_get ensure", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e); }
    let mut where_sql = String::new();
    let mut project_param: Option<String> = None;
    if let Some(p) = q.get("project") {
        let project = canonical_project_name(&st.cfg, p);
        if !project_access(&st, &ctx, &project) { return err(StatusCode::FORBIDDEN, "API key is not authorized for this project"); }
        project_param = Some(project);
        where_sql = "WHERE p.name=$1".into();
    } else if !ctx.is_admin {
        return err(StatusCode::BAD_REQUEST, "project is required");
    }
    let sql = format!(
        r#"SELECT l.*, p.description, p.path, p.host, p.stack, p.public_urls,
             COUNT(s.id) FILTER (WHERE s.status='active')::int as active_sessions,
             MAX(s.started_at) as last_session_at
           FROM agent_project_live_status l
           JOIN agent_projects p ON p.id = l.project_id
           LEFT JOIN agent_sessions s ON s.project_id = p.id
           {where_sql}
           GROUP BY l.project_id, l.project_name, l.status, l.phase, l.summary,
             l.current_task, l.next_action, l.blockers, l.risk, l.environment,
             l.updated_by, l.updated_at, p.description, p.path, p.host, p.stack, p.public_urls
           ORDER BY active_sessions DESC, l.updated_at DESC"#,
    );
    let mut query = sqlx::query(&sql);
    if let Some(p) = &project_param { query = query.bind(p); }
    match query.fetch_all(&st.pool).await {
        Ok(rows) => Json(json!({ "live_status": rows_to_json(&rows) })).into_response(),
        Err(e) => { log_err("live_status_get", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()) }
    }
}

pub async fn live_status_post(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_key(&st, &headers) { Ok(c) => c, Err(r) => return r };
    if !ctx.is_admin && body.get("project_id").is_some() {
        return err(StatusCode::BAD_REQUEST, "project_id requires an administrative agent key");
    }
    let project = canonical_project_name(&st.cfg, &{
        let p = s(&body, "project");
        if !p.is_empty() { p } else { let n = s(&body, "name"); if !n.is_empty() { n } else { s(&body, "project_name") } }
    });
    if !ctx.is_admin && project.is_empty() { return err(StatusCode::BAD_REQUEST, "project is required"); }
    if !project.is_empty() && !project_access(&st, &ctx, &project) {
        return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
    }
    let mut input = body.0.clone();
    if !ctx.is_admin {
        let found = sqlx::query("SELECT id FROM agent_projects WHERE name=$1 LIMIT 1").bind(&project)
            .fetch_optional(&st.pool).await;
        match found {
            Ok(Some(r)) => {
                let id: Uuid = r.get("id");
                if let Value::Object(m) = &mut input { m.insert("project".into(), json!(project)); m.insert("project_id".into(), json!(id.to_string())); }
            }
            Ok(None) => return err(StatusCode::NOT_FOUND, "project is not registered"),
            Err(e) => { log_err("live_status_post find", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); }
        }
    }
    match upsert_live_status(&st, &input).await {
        Ok(row) => Json(json!({ "ok": true, "live_status": row })).into_response(),
        Err(e) => { log_err("live_status_post", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e) }
    }
}

pub async fn sessions_start(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_key(&st, &headers) { Ok(c) => c, Err(r) => return r };
    let session_id = s(&body, "session_id");
    let tool_name = s(&body, "tool_name");
    if session_id.is_empty() || tool_name.is_empty() { return err(StatusCode::BAD_REQUEST, "session_id and tool_name required"); }
    let project = s(&body, "project");
    let mut project_id: Option<Uuid> = None;
    let project_name = if !project.is_empty() { canonical_project_name(&st.cfg, &project) } else { "unknown".to_string() };
    if !project.is_empty() {
        if !project_access(&st, &ctx, &project_name) { return err(StatusCode::FORBIDDEN, "API key is not authorized for this project"); }
        if ctx.is_admin {
            let sub = json!({ "name": project, "description": s(&body,"project_description"), "path": s(&body,"project_path"), "tags": body.get("tags").cloned().unwrap_or(json!([])) });
            match upsert_project(&st, &sub, false).await { Ok(id) => project_id = Some(id), Err(e) => { log_err("sessions_start upsert", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e); } }
        } else {
            match sqlx::query("SELECT id FROM agent_projects WHERE name=$1 LIMIT 1").bind(&project_name).fetch_optional(&st.pool).await {
                Ok(Some(r)) => project_id = Some(r.get("id")),
                Ok(None) => return err(StatusCode::NOT_FOUND, "project is not registered"),
                Err(e) => { log_err("sessions_start find", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); }
            }
        }
    } else if !ctx.is_admin {
        return err(StatusCode::BAD_REQUEST, "project is required");
    }
    if let Err(e) = sqlx::query("INSERT INTO agent_sessions (id, project_id, project_name, tool_name, status) VALUES ($1,$2,$3,$4,$5) ON CONFLICT (id) DO NOTHING")
        .bind(&session_id).bind(project_id).bind(&project_name).bind(&tool_name).bind("active")
        .execute(&st.pool).await { log_err("sessions_start insert", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); }
    if let Some(pid) = project_id {
        let mut live = json!({ "project_id": pid.to_string(), "project": project_name, "status": "active", "phase": "Active session", "current_task": format!("{tool_name} session active"), "updated_by": tool_name });
        let pd = s(&body, "project_description");
        if !pd.is_empty() { if let Value::Object(m) = &mut live { m.insert("summary".into(), json!(pd)); } }
        let _ = upsert_live_status(&st, &live).await;
    }
    Json(json!({ "ok": true, "session_id": session_id })).into_response()
}

pub async fn sessions_end(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_key(&st, &headers) { Ok(c) => c, Err(r) => return r };
    let session_id = s(&body, "session_id");
    if session_id.is_empty() { return err(StatusCode::BAD_REQUEST, "session_id required"); }
    let sess = match sqlx::query("SELECT project_name FROM agent_sessions WHERE id=$1 LIMIT 1").bind(&session_id).fetch_optional(&st.pool).await {
        Ok(v) => v, Err(e) => { log_err("sessions_end lookup", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); }
    };
    let sess = match sess { Some(r) => r, None => return err(StatusCode::NOT_FOUND, "session not found") };
    let pname: String = sess.get("project_name");
    if !project_access(&st, &ctx, &pname) { return err(StatusCode::FORBIDDEN, "API key is not authorized for this project"); }
    let mut final_summary = opt_s(&body, "summary");
    let commit_message = s(&body, "commit_message");
    let files_changed = s(&body, "files_changed");
    if final_summary.as_deref().unwrap_or("").is_empty() && !commit_message.is_empty() {
        let user = if files_changed.is_empty() { format!("Commit: {commit_message}") } else { format!("Commit: {commit_message}. Files changed: {files_changed}") };
        if let Ok(sum) = call_deepseek(&st, "You summarize code changes in 1-2 sentences based on commit info. Be concise.", &user).await {
            final_summary = Some(sum);
        }
    }
    let ended = sqlx::query(
        r#"UPDATE agent_sessions SET status='completed', ended_at=NOW(), summary=$2, commit_sha=$3, commit_message=$4, files_changed=$5::int WHERE id=$1
           RETURNING project_id, project_name, tool_name"#,
    )
    .bind(&session_id).bind(&final_summary).bind(opt_s(&body,"commit_sha")).bind(opt_s(&body,"commit_message")).bind(opt_s(&body,"files_changed"))
    .fetch_optional(&st.pool).await;
    let ended = match ended { Ok(v) => v, Err(e) => { log_err("sessions_end update", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); } };
    if let Some(r) = ended {
        let pid: Option<Uuid> = r.try_get("project_id").ok();
        let pn: String = r.get("project_name");
        if let Some(pid) = pid {
            let tn: String = r.try_get("tool_name").unwrap_or_default();
            let mut live = json!({ "project_id": pid.to_string(), "project": pn, "status": "active", "phase": "Last session completed", "current_task": "", "updated_by": tn });
            if let Some(sum) = &final_summary { if !sum.is_empty() { if let Value::Object(m) = &mut live { m.insert("summary".into(), json!(sum)); } } }
            let _ = upsert_live_status(&st, &live).await;
        }
        let auto_digest = body.get("auto_digest").and_then(Value::as_bool).unwrap_or(true);
        if auto_digest {
            if let Some(sum) = final_summary.filter(|s| s.chars().count() >= 40) {
                let st_bg = st.clone();
                let principal_id = format!("key:{}", &ctx.digest[..ctx.digest.len().min(12)]);
                let proj_name = if pn != "unknown" && !pn.is_empty() { Some(pn) } else { None };
                tokio::spawn(crate::digest::digest_session_summary(
                    st_bg,
                    principal_id,
                    pid,
                    proj_name,
                    session_id.clone(),
                    sum,
                ));
            }
        }
    }
    Json(json!({ "ok": true })).into_response()
}

pub async fn sessions_get(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let ctx = match require_key(&st, &headers) { Ok(c) => c, Err(r) => return r };
    let limit: i64 = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(20).clamp(1, 100);
    let offset: i64 = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0).max(0);
    let mut sql = "SELECT * FROM agent_sessions WHERE 1=1".to_string();
    let mut count_sql = "SELECT COUNT(*)::int AS total FROM agent_sessions WHERE 1=1".to_string();
    let mut params: Vec<String> = vec![];
    if let Some(p) = q.get("project") {
        let cp = canonical_project_name(&st.cfg, p);
        if !project_access(&st, &ctx, &cp) { return err(StatusCode::FORBIDDEN, "API key is not authorized for this project"); }
        params.push(cp);
        sql += &format!(" AND project_name=${}", params.len());
        count_sql += &format!(" AND project_name=${}", params.len());
    } else if !ctx.is_admin {
        return err(StatusCode::BAD_REQUEST, "project is required");
    }
    if let Some(status) = q.get("status") {
        params.push(status.clone());
        sql += &format!(" AND status=${}", params.len());
        count_sql += &format!(" AND status=${}", params.len());
    }
    let mut cq = sqlx::query(&count_sql);
    for p in &params { cq = cq.bind(p); }
    let total: i32 = match cq.fetch_one(&st.pool).await { Ok(r) => r.try_get("total").unwrap_or(0), Err(e) => { log_err("sessions_get count", &e); return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()); } };
    params.push(limit.to_string());
    sql += &format!(" ORDER BY CASE WHEN status='active' THEN 0 ELSE 1 END, started_at DESC LIMIT ${}", params.len());
    params.push(offset.to_string());
    sql += &format!(" OFFSET ${}", params.len());
    // rebind: text params for project/status; limit/offset as bigint
    let mut query = sqlx::query(&sql);
    let n = params.len();
    for (i, p) in params.iter().enumerate() {
        if i >= n - 2 { query = query.bind(p.parse::<i64>().unwrap_or(0)); } else { query = query.bind(p); }
    }
    match query.fetch_all(&st.pool).await {
        Ok(rows) => Json(json!({ "sessions": rows_to_json(&rows), "total": total, "limit": limit, "offset": offset })).into_response(),
        Err(e) => { log_err("sessions_get", &e); err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn coalesce_present_vs_absent() {
        let input = json!({ "status": "active", "phase": null });
        // present string -> Some(value)
        assert_eq!(coalesce_val(&input, "status"), Some("active".to_string()));
        // present null -> Some("") (Node: String(null ?? '') => '')
        assert_eq!(coalesce_val(&input, "phase"), Some(String::new()));
        // absent -> None (keeps existing via COALESCE)
        assert_eq!(coalesce_val(&input, "summary"), None);
    }

    #[test]
    fn arr_and_opt_helpers() {
        let input = json!({ "tags": ["a", "b"], "name": "x", "n": 5 });
        assert_eq!(arr(&input, "tags"), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(arr(&input, "missing"), Vec::<String>::new());
        assert_eq!(opt_s(&input, "name"), Some("x".to_string()));
        assert_eq!(opt_s(&input, "missing"), None);
        assert_eq!(opt_s(&input, "n"), Some("5".to_string()));
    }
}
