// Replay reconciliation for failed-open observations and duplicate subjects:
//   POST /api/agent/observe/reconcile-pending  (admin)

use super::*;

const DEFAULT_RECONCILE_LIMIT: i64 = 20;
const MAX_RECONCILE_LIMIT: i64 = 50;

struct PendingFact {
    id: i64,
    statement: String,
    subject: Option<String>,
    observed_at: chrono::DateTime<chrono::Utc>,
}

async fn find_candidates_excluding(
    st: &AppState,
    exclude_id: i64,
    subject: Option<&str>,
    query_emb: Option<&[f32]>,
) -> Result<Vec<Candidate>, sqlx::Error> {
    let mut out: Vec<Candidate> = Vec::new();
    if let Some(subj) = subject {
        let rows = sqlx::query(
            "SELECT id, statement, subject, observed_at, verified_against
             FROM agent_knowledge.facts
             WHERE invalidated_at IS NULL AND id <> $1 AND subject IS NOT DISTINCT FROM $2
             ORDER BY observed_at DESC LIMIT $3",
        )
        .bind(exclude_id)
        .bind(subj)
        .bind(CANDIDATE_LIMIT)
        .fetch_all(&st.pool)
        .await?;
        out.extend(rows.iter().map(candidate_from_row));
    }
    if let Some(emb) = query_emb {
        let mut tx = st.pool.begin().await?;
        sqlx::query("SET LOCAL hnsw.ef_search = 100")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL hnsw.iterative_scan = 'relaxed_order'")
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(
            "SELECT id, statement, subject, observed_at, verified_against
             FROM agent_knowledge.facts
             WHERE invalidated_at IS NULL AND id <> $1 AND embedding IS NOT NULL
               AND (embedding <=> $2::vector) < $3
             ORDER BY embedding <=> $2::vector LIMIT $4",
        )
        .bind(exclude_id)
        .bind(embed::vector_literal(emb))
        .bind(CANDIDATE_MAX_DISTANCE)
        .bind(CANDIDATE_LIMIT)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        for r in &rows {
            let c = candidate_from_row(r);
            if !out.iter().any(|x| x.id == c.id) {
                out.push(c);
            }
        }
    }
    out.truncate(CANDIDATE_CAP);
    Ok(out)
}

async fn resolve_target_ids(
    st: &AppState,
    explicit_ids: Option<Vec<i64>>,
    project_id: Option<uuid::Uuid>,
    limit: usize,
    scan_duplicates: bool,
) -> Result<Vec<i64>, sqlx::Error> {
    let mut ids: Vec<i64> = Vec::new();
    if let Some(list) = explicit_ids {
        for id in list {
            if id > 0 && !ids.contains(&id) {
                ids.push(id);
                if ids.len() >= limit {
                    break;
                }
            }
        }
        return Ok(ids);
    }

    for id in st.drain_pending_reconcile(limit) {
        if id > 0 && !ids.contains(&id) {
            ids.push(id);
        }
    }

    if ids.len() < limit && scan_duplicates {
        let remaining = (limit - ids.len()) as i64;
        let rows: Vec<(i64,)> = sqlx::query_as(
            "WITH dup_subjects AS (
                 SELECT subject
                 FROM agent_knowledge.facts
                 WHERE invalidated_at IS NULL
                   AND subject IS NOT NULL
                   AND ($1::uuid IS NULL OR project_id = $1::uuid)
                 GROUP BY subject
                 HAVING COUNT(*) > 1
             )
             SELECT f.id
             FROM agent_knowledge.facts f
             JOIN dup_subjects d ON d.subject = f.subject
             WHERE f.invalidated_at IS NULL
               AND ($1::uuid IS NULL OR f.project_id = $1::uuid)
               AND NOT (f.id = ANY($2::bigint[]))
             ORDER BY f.observed_at DESC, f.id DESC
             LIMIT $3",
        )
        .bind(project_id)
        .bind(&ids)
        .bind(remaining)
        .fetch_all(&st.pool)
        .await?;
        for (id,) in rows {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

pub async fn agent_reconcile_pending(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers) {
        return r;
    }
    let b = body.map(|j| j.0).unwrap_or_else(|| json!({}));
    let dry_run = b.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let scan_duplicates = b
        .get("scan_duplicates")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = b
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_RECONCILE_LIMIT)
        .clamp(1, MAX_RECONCILE_LIMIT) as usize;

    let project_id: Option<uuid::Uuid> = match b.get("project").and_then(Value::as_str) {
        Some(p) if !p.trim().is_empty() => {
            let canonical = canonical_project_name(&st.cfg, p);
            match sqlx::query_scalar::<_, uuid::Uuid>(
                "SELECT id FROM agent_projects WHERE name = $1 OR lower(name) = lower($1)
                 ORDER BY (name = $1) DESC LIMIT 1",
            )
            .bind(&canonical)
            .fetch_optional(&st.pool)
            .await
            {
                Ok(Some(pid)) => Some(pid),
                Ok(None) => return bad("project is not registered"),
                Err(e) => {
                    log_err("reconcile-pending project lookup", &e);
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
                }
            }
        }
        _ => None,
    };

    let explicit_ids: Option<Vec<i64>> = b
        .get("fact_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .filter(|v: &Vec<i64>| !v.is_empty());

    let target_ids = match resolve_target_ids(&st, explicit_ids, project_id, limit, scan_duplicates).await {
        Ok(ids) => ids,
        Err(e) => {
            log_err("reconcile-pending select", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let mut kept: Vec<i64> = Vec::new();
    let mut deduped: Vec<i64> = Vec::new();
    let mut superseded: Vec<i64> = Vec::new();
    let mut failed_open: Vec<i64> = Vec::new();
    let mut details: Vec<Value> = Vec::new();

    for fid in target_ids {
        let row = match sqlx::query(
            "SELECT id, statement, subject, observed_at
             FROM agent_knowledge.facts
             WHERE id = $1 AND invalidated_at IS NULL",
        )
        .bind(fid)
        .fetch_optional(&st.pool)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                log_err("reconcile-pending load fact", &e);
                failed_open.push(fid);
                details.push(json!({ "id": fid, "outcome": "failed-open", "reason": "db_error", "retryable": true }));
                continue;
            }
        };
        let Some(r) = row else {
            continue; // already invalidated during an earlier step
        };
        let f = PendingFact {
            id: r.get("id"),
            statement: r.get("statement"),
            subject: r.get("subject"),
            observed_at: r.get("observed_at"),
        };

        let query_emb = embed::embed_query(&f.statement).await;
        if query_emb.is_none() && f.subject.is_none() {
            kept.push(f.id);
            details.push(json!({ "id": f.id, "outcome": "kept", "reason": "no_embedding_or_subject" }));
            continue;
        }
        let candidates = match find_candidates_excluding(&st, f.id, f.subject.as_deref(), query_emb.as_deref()).await {
            Ok(c) => c,
            Err(e) => {
                log_err("reconcile-pending candidates", &e);
                if !dry_run {
                    st.enqueue_pending_reconcile(f.id);
                }
                failed_open.push(f.id);
                details.push(json!({ "id": f.id, "outcome": "failed-open", "reason": "candidate_lookup_error", "retryable": true }));
                continue;
            }
        };
        if candidates.is_empty() {
            kept.push(f.id);
            details.push(json!({ "id": f.id, "outcome": "kept", "reason": "no_candidates" }));
            continue;
        }

        match reconcile_llm(&st, &f.statement, f.subject.as_deref(), &candidates).await {
            Ok(Decision::Add) => {
                kept.push(f.id);
                details.push(json!({ "id": f.id, "outcome": "kept", "reason": "distinct" }));
            }
            Ok(Decision::Noop { target }) => {
                if !dry_run {
                    let mut tx = match st.pool.begin().await {
                        Ok(tx) => tx,
                        Err(e) => {
                            log_err("reconcile-pending noop begin", &e);
                            st.enqueue_pending_reconcile(f.id);
                            failed_open.push(f.id);
                            continue;
                        }
                    };
                    let inv = sqlx::query(
                        "UPDATE agent_knowledge.facts
                         SET invalidated_at = now(), superseded_by = $2
                         WHERE id = $1 AND invalidated_at IS NULL",
                    )
                    .bind(f.id)
                    .bind(target)
                    .execute(&mut *tx)
                    .await;
                    let bump = sqlx::query(
                        "UPDATE agent_knowledge.facts
                         SET observed_at = GREATEST(observed_at, $2), observe_count = observe_count + 1
                         WHERE id = $1 AND invalidated_at IS NULL",
                    )
                    .bind(target)
                    .bind(f.observed_at)
                    .execute(&mut *tx)
                    .await;
                    if inv.is_ok() && bump.is_ok() && tx.commit().await.is_ok() {
                        deduped.push(f.id);
                    } else {
                        st.enqueue_pending_reconcile(f.id);
                        failed_open.push(f.id);
                        continue;
                    }
                } else {
                    deduped.push(f.id);
                }
                details.push(json!({ "id": f.id, "outcome": "deduped", "target": target }));
            }
            Ok(Decision::Supersede { ids }) => {
                if !dry_run {
                    match sqlx::query(
                        "UPDATE agent_knowledge.facts
                         SET invalidated_at = now(), superseded_by = $1
                         WHERE id = ANY($2::bigint[]) AND id <> $1 AND invalidated_at IS NULL
                         RETURNING id",
                    )
                    .bind(f.id)
                    .bind(&ids)
                    .fetch_all(&st.pool)
                    .await
                    {
                        Ok(rows) => {
                            let applied: Vec<i64> = rows.iter().map(|r| r.get("id")).collect();
                            for sid in &applied {
                                if !superseded.contains(sid) {
                                    superseded.push(*sid);
                                }
                            }
                            details.push(json!({ "id": f.id, "outcome": "superseded", "superseded": applied }));
                        }
                        Err(e) => {
                            log_err("reconcile-pending supersede", &e);
                            st.enqueue_pending_reconcile(f.id);
                            failed_open.push(f.id);
                        }
                    }
                } else {
                    for sid in &ids {
                        if !superseded.contains(sid) {
                            superseded.push(*sid);
                        }
                    }
                    details.push(json!({ "id": f.id, "outcome": "superseded", "superseded": ids }));
                }
            }
            Err(skip) => {
                if skip.retryable && !dry_run {
                    st.enqueue_pending_reconcile(f.id);
                }
                failed_open.push(f.id);
                details.push(json!({
                    "id": f.id,
                    "outcome": "failed-open",
                    "reason": skip.reason,
                    "retryable": skip.retryable,
                }));
            }
        }
    }

    let processed = details.len();
    Json(json!({
        "ok": true,
        "dry_run": dry_run,
        "processed": processed,
        "kept": kept,
        "deduped": deduped,
        "superseded": superseded,
        "failed_open": failed_open,
        "still_pending": st.pending_reconcile_len(),
        "details": details,
    }))
    .into_response()
}
