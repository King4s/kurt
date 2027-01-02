// Staleness & duplicate-subject audit endpoint:
//   POST /api/agent/facts/audit  (any valid key; project-scoped for non-admin)

use super::*;

const DEFAULT_STALE_DAYS: i64 = 30;
const DEFAULT_AUDIT_LIMIT: i64 = 25;
const MAX_AUDIT_LIMIT: i64 = 100;

pub async fn agent_facts_audit(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let b = body.map(|j| j.0).unwrap_or_else(|| json!({}));
    let stale_days = b
        .get("stale_days")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_STALE_DAYS)
        .clamp(1, 365);
    let limit = b
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_AUDIT_LIMIT)
        .clamp(1, MAX_AUDIT_LIMIT);

    let (project_id, project_name): (Option<uuid::Uuid>, Option<String>) =
        match b.get("project").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => {
                let canonical = canonical_project_name(&st.cfg, p);
                if !st.auth.can_access_project(&st.cfg, &ctx, &canonical) {
                    return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
                }
                match sqlx::query(
                    "SELECT id, name FROM agent_projects
                     WHERE name = $1 OR lower(name) = lower($1)
                     ORDER BY (name = $1) DESC LIMIT 1",
                )
                .bind(&canonical)
                .fetch_optional(&st.pool)
                .await
                {
                    Ok(Some(r)) => (Some(r.get("id")), Some(r.get("name"))),
                    Ok(None) => return bad("project is not registered"),
                    Err(e) => {
                        log_err("facts audit project lookup", &e);
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
                    }
                }
            }
            _ => (None, None),
        };

    let allowed_projects: Option<Vec<String>> = if ctx.is_admin {
        None
    } else {
        let allowed = st.auth.project_names_for(&ctx).unwrap_or_default();
        if allowed.is_empty() {
            return err(StatusCode::FORBIDDEN, "API key has no project scopes");
        }
        Some(allowed)
    };

    let summary_row = match sqlx::query(
        "SELECT
             COUNT(*)::bigint AS active_total,
             COUNT(*) FILTER (WHERE f.observed_at < now() - make_interval(days => $1::int))::bigint AS stale_total,
             COUNT(*) FILTER (WHERE f.embedding IS NULL)::bigint AS missing_embeddings
         FROM agent_knowledge.facts f
         WHERE f.invalidated_at IS NULL
           AND ($2::uuid IS NULL OR f.project_id = $2::uuid)
           AND ($3::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($3::text[])))",
    )
    .bind(stale_days as i32)
    .bind(project_id)
    .bind(allowed_projects.as_ref())
    .fetch_one(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("facts audit summary", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let by_project_rows = match sqlx::query(
        "SELECT
             COALESCE(p.name, '(global)') AS project,
             COUNT(*)::bigint AS active_count,
             COUNT(*) FILTER (WHERE f.observed_at < now() - make_interval(days => $1::int))::bigint AS stale_count
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         WHERE f.invalidated_at IS NULL
           AND ($2::uuid IS NULL OR f.project_id = $2::uuid)
           AND ($3::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($3::text[])))
         GROUP BY COALESCE(p.name, '(global)')
         HAVING COUNT(*) FILTER (WHERE f.observed_at < now() - make_interval(days => $1::int)) > 0
         ORDER BY stale_count DESC, project ASC",
    )
    .bind(stale_days as i32)
    .bind(project_id)
    .bind(allowed_projects.as_ref())
    .fetch_all(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("facts audit by project", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let oldest_rows = match sqlx::query(
        "SELECT
             f.id, f.subject, p.name AS project, f.observed_at,
             EXTRACT(DAY FROM now() - f.observed_at)::bigint AS age_days,
             f.verified_against, f.statement
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         WHERE f.invalidated_at IS NULL
           AND f.observed_at < now() - make_interval(days => $1::int)
           AND ($2::uuid IS NULL OR f.project_id = $2::uuid)
           AND ($3::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($3::text[])))
         ORDER BY f.observed_at ASC, f.id ASC
         LIMIT $4",
    )
    .bind(stale_days as i32)
    .bind(project_id)
    .bind(allowed_projects.as_ref())
    .bind(limit)
    .fetch_all(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("facts audit oldest stale", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let dup_rows = match sqlx::query(
        "SELECT
             f.subject,
             COALESCE(p.name, '(global)') AS project,
             COUNT(*)::bigint AS count,
             array_agg(f.id ORDER BY f.observed_at DESC, f.id DESC) AS fact_ids,
             MIN(f.observed_at) AS oldest_observed_at,
             MAX(f.observed_at) AS newest_observed_at
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         WHERE f.invalidated_at IS NULL
           AND f.subject IS NOT NULL
           AND ($1::uuid IS NULL OR f.project_id = $1::uuid)
           AND ($2::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($2::text[])))
         GROUP BY f.subject, COALESCE(p.name, '(global)')
         HAVING COUNT(*) > 1
         ORDER BY COUNT(*) DESC, MAX(f.observed_at) DESC
         LIMIT $3",
    )
    .bind(project_id)
    .bind(allowed_projects.as_ref())
    .bind(limit)
    .fetch_all(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("facts audit duplicates", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let known_projects: Vec<String> = sqlx::query_scalar("SELECT name FROM agent_projects")
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default();

    let all_active_rows = sqlx::query(
        "SELECT
             f.id, f.subject, p.name AS project, f.observed_at,
             (f.observed_at < now() - make_interval(days => $1::int)) AS is_stale,
             f.verified_against, f.statement
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         WHERE f.invalidated_at IS NULL
           AND ($2::uuid IS NULL OR f.project_id = $2::uuid)
           AND ($3::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($3::text[])))
         ORDER BY f.observed_at DESC, f.id DESC",
    )
    .bind(stale_days as i32)
    .bind(project_id)
    .bind(allowed_projects.as_ref())
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();

    let ts = |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut verified_fresh_total: i64 = 0;
    let mut manual_fresh_total: i64 = 0;
    let mut mis_scoped_all: Vec<Value> = Vec::new();
    let mut versioned_all: Vec<Value> = Vec::new();

    for r in &all_active_rows {
        let is_stale: bool = r.get("is_stale");
        let verified_against: String = r.get("verified_against");
        let subj: Option<String> = r.get("subject");
        let proj: Option<String> = r.get("project");
        let obs: chrono::DateTime<chrono::Utc> = r.get("observed_at");
        let stmt: String = r.get("statement");
        let fid: i64 = r.get("id");

        if !is_stale {
            if hygiene::is_verified_source(&verified_against) {
                verified_fresh_total += 1;
            } else {
                manual_fresh_total += 1;
            }
        }
        if let Some(s) = subj.as_deref() {
            if let Some((suggested, reason)) = hygiene::detect_scope_mismatch(
                s,
                proj.as_deref(),
                &known_projects,
                &st.cfg.scope_prefix_rules,
            ) {
                mis_scoped_all.push(json!({
                    "id": fid,
                    "subject": s,
                    "project": proj,
                    "suggested_project": suggested,
                    "reason": reason,
                    "observed_at": ts(obs),
                    "verified_against": verified_against,
                    "statement": stmt,
                }));
            }
            if hygiene::has_versioned_subject(s) {
                versioned_all.push(json!({
                    "id": fid,
                    "subject": s,
                    "project": proj,
                    "observed_at": ts(obs),
                    "statement": stmt,
                }));
            }
        }
    }

    let mis_scoped_total = mis_scoped_all.len() as i64;
    let versioned_subject_total = versioned_all.len() as i64;
    mis_scoped_all.truncate(limit as usize);
    versioned_all.truncate(limit as usize);

    let pending_count = if ctx.is_admin { st.pending_reconcile_len() } else { 0 };

    let stale_by_project: Vec<Value> = by_project_rows
        .iter()
        .map(|r| {
            json!({
                "project": r.get::<String, _>("project"),
                "active_count": r.get::<i64, _>("active_count"),
                "stale_count": r.get::<i64, _>("stale_count"),
            })
        })
        .collect();

    let oldest_stale: Vec<Value> = oldest_rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<i64, _>("id"),
                "subject": r.get::<Option<String>, _>("subject"),
                "project": r.get::<Option<String>, _>("project"),
                "observed_at": ts(r.get("observed_at")),
                "age_days": r.get::<i64, _>("age_days"),
                "verified_against": r.get::<String, _>("verified_against"),
                "statement": r.get::<String, _>("statement"),
            })
        })
        .collect();

    let duplicate_subjects: Vec<Value> = dup_rows
        .iter()
        .map(|r| {
            json!({
                "subject": r.get::<String, _>("subject"),
                "project": r.get::<String, _>("project"),
                "count": r.get::<i64, _>("count"),
                "fact_ids": r.get::<Vec<i64>, _>("fact_ids"),
                "oldest_observed_at": ts(r.get("oldest_observed_at")),
                "newest_observed_at": ts(r.get("newest_observed_at")),
            })
        })
        .collect();

    Json(json!({
        "stale_days": stale_days,
        "project": project_name,
        "summary": {
            "active_total": summary_row.get::<i64, _>("active_total"),
            "stale_total": summary_row.get::<i64, _>("stale_total"),
            "verified_fresh_total": verified_fresh_total,
            "manual_fresh_total": manual_fresh_total,
            "mis_scoped_total": mis_scoped_total,
            "versioned_subject_total": versioned_subject_total,
            "missing_embeddings": summary_row.get::<i64, _>("missing_embeddings"),
            "pending_reconcile_count": pending_count,
        },
        "stale_by_project": stale_by_project,
        "oldest_stale": oldest_stale,
        "duplicate_subjects": duplicate_subjects,
        "mis_scoped": mis_scoped_all,
        "versioned_subjects": versioned_all,
    }))
    .into_response()
}
