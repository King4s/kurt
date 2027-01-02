// Admin review inbox for self-learning `brain_items` candidates:
//   POST /api/agent/brain/candidates  (admin)
//   POST /api/agent/brain/promote     (admin)
//   POST /api/agent/brain/reject      (admin)

use crate::facts::{observe_fact, ObserveInput};
use crate::{err, log_err, require_admin, AppState};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

fn split_subject_prefix(claim: &str) -> (Option<String>, String) {
    let trimmed = claim.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let subj = rest[..end].trim();
            let body = rest[end + 1..].trim();
            if !subj.is_empty() && subj.chars().count() <= 200 && !body.is_empty() {
                return (Some(subj.to_string()), body.to_string());
            }
        }
    }
    (None, trimmed.to_string())
}

pub async fn candidates(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers) {
        return r;
    }
    let b = body.map(|j| j.0).unwrap_or_else(|| json!({}));
    let status = b
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| matches!(*s, "candidate" | "verified" | "rejected" | "stale"))
        .unwrap_or("candidate");
    let limit = b
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(25)
        .clamp(1, 100);

    let rows = match sqlx::query(
        "SELECT bi.id, bi.claim, bi.kind, bi.status, bi.evidence_ref, bi.source_ref,
                bi.observed_at, bi.created_by, bi.project_id, p.name AS project
         FROM agent_knowledge.brain_items bi
         LEFT JOIN public.agent_projects p ON p.id = bi.project_id
         WHERE bi.status = $1
         ORDER BY bi.observed_at DESC, bi.id DESC
         LIMIT $2",
    )
    .bind(status)
    .bind(limit)
    .fetch_all(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("brain candidates list", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let claim: String = r.get("claim");
            let (subj, body_text) = split_subject_prefix(&claim);
            json!({
                "id": r.get::<i64, _>("id"),
                "subject": subj,
                "claim": body_text,
                "raw_claim": claim,
                "kind": r.get::<String, _>("kind"),
                "status": r.get::<String, _>("status"),
                "project": r.get::<Option<String>, _>("project"),
                "evidence_ref": r.get::<Option<String>, _>("evidence_ref"),
                "source_ref": r.get::<Option<String>, _>("source_ref"),
                "created_by": r.get::<String, _>("created_by"),
                "observed_at": r.get::<chrono::DateTime<chrono::Utc>, _>("observed_at")
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            })
        })
        .collect();

    Json(json!({
        "ok": true,
        "status": status,
        "count": items.len(),
        "candidates": items,
    }))
    .into_response()
}

pub async fn promote(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    let ctx = match require_admin(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let Some(id) = body.get("id").and_then(Value::as_i64).filter(|&v| v > 0) else {
        return err(StatusCode::BAD_REQUEST, "positive integer id is required");
    };

    let row = match sqlx::query(
        "SELECT bi.id, bi.claim, bi.status, bi.project_id, bi.source_ref, bi.evidence_ref,
                p.name AS project_name
         FROM agent_knowledge.brain_items bi
         LEFT JOIN public.agent_projects p ON p.id = bi.project_id
         WHERE bi.id = $1",
    )
    .bind(id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return err(StatusCode::NOT_FOUND, "candidate not found"),
        Err(e) => {
            log_err("brain promote load", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let current_status: String = row.get("status");
    if current_status != "candidate" {
        return err(
            StatusCode::CONFLICT,
            &format!("brain item is already {current_status}"),
        );
    }

    let raw_claim: String = row.get("claim");
    let (parsed_subj, clean_statement) = split_subject_prefix(&raw_claim);
    let subject = body
        .get("subject")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or(parsed_subj);
    let verified_against = body
        .get("verified_against")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| Some("manual".to_string()));
    let created_by = body
        .get("agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 64)
        .map(String::from)
        .unwrap_or_else(|| format!("key:{}", &ctx.digest[..ctx.digest.len().min(12)]));

    let input = ObserveInput {
        statement: clean_statement.chars().take(1000).collect(),
        subject,
        project_id: row.get::<Option<Uuid>, _>("project_id"),
        project_name: row.get::<Option<String>, _>("project_name"),
        source_path: row.get::<Option<String>, _>("source_ref"),
        verified_against,
        confidence: None,
        created_by,
    };

    let observe_res = match observe_fact(&st, &input).await {
        Ok(v) => v,
        Err(e) => {
            log_err("brain promote observe", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "failed to promote candidate to fact");
        }
    };

    if let Err(e) = sqlx::query(
        "UPDATE agent_knowledge.brain_items SET status = 'verified', observed_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(&st.pool)
    .await
    {
        log_err("brain promote status update", &e);
    }

    Json(json!({
        "ok": true,
        "brain_item_id": id,
        "status": "verified",
        "observe": observe_res,
    }))
    .into_response()
}

pub async fn reject(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers) {
        return r;
    }
    let Some(id) = body.get("id").and_then(Value::as_i64).filter(|&v| v > 0) else {
        return err(StatusCode::BAD_REQUEST, "positive integer id is required");
    };
    let res = match sqlx::query(
        "UPDATE agent_knowledge.brain_items
         SET status = 'rejected'
         WHERE id = $1 AND status = 'candidate'",
    )
    .bind(id)
    .execute(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("brain reject", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };
    if res.rows_affected() == 0 {
        return err(StatusCode::NOT_FOUND, "candidate not found or already reviewed");
    }
    Json(json!({
        "ok": true,
        "brain_item_id": id,
        "status": "rejected",
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_subject_prefix_extracts_slug_and_statement() {
        assert_eq!(
            split_subject_prefix("[infra/db] Uses Postgres 16."),
            (Some("infra/db".to_string()), "Uses Postgres 16.".to_string())
        );
        assert_eq!(
            split_subject_prefix("Plain statement without bracket."),
            (None, "Plain statement without bracket.".to_string())
        );
    }
}
