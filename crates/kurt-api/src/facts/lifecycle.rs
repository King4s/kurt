// Explicit fact lifecycle endpoints:
//   POST /api/agent/facts/:id/retract  (admin)
//   POST /api/agent/facts/:id/verify   (admin)

use super::*;
use axum::extract::Path;

fn parse_agent(body: &Value, key_digest: &str) -> Result<String, Response> {
    match body.get("agent").and_then(Value::as_str) {
        Some(a) if !a.trim().is_empty() => {
            let a = a.trim().to_string();
            if a.chars().count() > 64 {
                Err(bad("agent must be at most 64 characters"))
            } else {
                Ok(a)
            }
        }
        _ => Ok(format!("key:{}", &key_digest[..12.min(key_digest.len())])),
    }
}

fn validate_retract_args(
    id: i64,
    superseded_by: Option<i64>,
    reason: Option<&str>,
) -> Result<(), &'static str> {
    if id <= 0 {
        return Err("fact id must be positive");
    }
    if let Some(target) = superseded_by {
        if target <= 0 {
            return Err("superseded_by must be a positive fact id");
        }
        if target == id {
            return Err("fact cannot supersede itself");
        }
    }
    if let Some(r) = reason {
        if r.chars().count() > 500 {
            return Err("reason must be at most 500 characters");
        }
    }
    Ok(())
}

fn validate_verify_args(
    id: i64,
    verified_against: Option<&str>,
    confidence: Option<f64>,
) -> Result<Option<f32>, &'static str> {
    if id <= 0 {
        return Err("fact id must be positive");
    }
    if let Some(v) = verified_against {
        if !valid_verified_against(v) {
            return Err(
                "verified_against must match <kind>[:detail] with kind in file|container|db|api|manual",
            );
        }
    }
    match confidence {
        None => Ok(None),
        Some(c) if (0.0..=1.0).contains(&c) => Ok(Some(c as f32)),
        Some(_) => Err("confidence must be a number between 0 and 1"),
    }
}

async fn missing_or_invalidated(st: &AppState, id: i64) -> Response {
    let exists: Option<Option<chrono::DateTime<chrono::Utc>>> =
        sqlx::query_scalar("SELECT invalidated_at FROM agent_knowledge.facts WHERE id = $1")
            .bind(id)
            .fetch_optional(&st.pool)
            .await
            .ok()
            .flatten();
    match exists {
        Some(Some(_)) => err(StatusCode::CONFLICT, "fact is already invalidated"),
        Some(None) => err(StatusCode::CONFLICT, "fact state changed concurrently"),
        None => err(StatusCode::NOT_FOUND, "fact not found"),
    }
}

pub async fn agent_fact_retract(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Option<Json<Value>>,
) -> Response {
    let ctx = match require_admin(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let b = body.map(|j| j.0).unwrap_or_else(|| json!({}));
    let reason = b
        .get("reason")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let superseded_by = match b.get("superseded_by") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_i64() {
            Some(tid) => Some(tid),
            None => return bad("superseded_by must be an integer fact id"),
        },
    };
    if let Err(msg) = validate_retract_args(id, superseded_by, reason.as_deref()) {
        return bad(msg);
    }
    let created_by = match parse_agent(&b, &ctx.digest) {
        Ok(a) => a,
        Err(r) => return r,
    };

    if let Some(target_id) = superseded_by {
        let target_active: Option<bool> = sqlx::query_scalar(
            "SELECT (invalidated_at IS NULL) FROM agent_knowledge.facts WHERE id = $1",
        )
        .bind(target_id)
        .fetch_optional(&st.pool)
        .await
        .ok()
        .flatten();
        match target_active {
            Some(true) => {}
            Some(false) => return bad("superseded_by target fact is already invalidated"),
            None => return bad("superseded_by target fact not found"),
        }
    }

    let row = match sqlx::query(
        "UPDATE agent_knowledge.facts
         SET invalidated_at = now(), superseded_by = COALESCE($2, superseded_by)
         WHERE id = $1 AND invalidated_at IS NULL
         RETURNING statement, subject, project_id, source_path, verified_against, confidence",
    )
    .bind(id)
    .bind(superseded_by)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("fact retract", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let Some(r) = row else {
        return missing_or_invalidated(&st, id).await;
    };

    let input = ObserveInput {
        statement: r.get("statement"),
        subject: r.get("subject"),
        project_id: r.get("project_id"),
        project_name: None,
        source_path: r.get("source_path"),
        verified_against: Some(r.get::<String, _>("verified_against")),
        confidence: r.get("confidence"),
        created_by,
    };
    let recon_note = reason.as_deref().unwrap_or("manual-retract");
    let superseded_list = superseded_by.map(|t| vec![t]).unwrap_or_default();
    let journal = journal_append(&st, &input, "retract", id, &superseded_list, recon_note).await;

    Json(json!({
        "ok": true,
        "action": "retract",
        "id": id,
        "superseded_by": superseded_by,
        "reason": reason,
        "journal": journal,
    }))
    .into_response()
}

pub async fn agent_fact_verify(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Option<Json<Value>>,
) -> Response {
    let ctx = match require_admin(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let b = body.map(|j| j.0).unwrap_or_else(|| json!({}));
    let verified_against = b
        .get("verified_against")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string());
    let confidence_raw = match b.get("confidence") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64() {
            Some(c) => Some(c),
            None => return bad("confidence must be a number between 0 and 1"),
        },
    };
    let confidence = match validate_verify_args(id, verified_against.as_deref(), confidence_raw) {
        Ok(c) => c,
        Err(msg) => return bad(msg),
    };
    let created_by = match parse_agent(&b, &ctx.digest) {
        Ok(a) => a,
        Err(r) => return r,
    };

    let row = match sqlx::query(
        "UPDATE agent_knowledge.facts
         SET observed_at = now(),
             observe_count = observe_count + 1,
             verified_against = COALESCE($2, verified_against),
             confidence = COALESCE($3, confidence)
         WHERE id = $1 AND invalidated_at IS NULL
         RETURNING statement, subject, project_id, source_path, observed_at,
                   observe_count, verified_against, confidence",
    )
    .bind(id)
    .bind(&verified_against)
    .bind(confidence)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("fact verify", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let Some(r) = row else {
        return missing_or_invalidated(&st, id).await;
    };

    let observed_at: chrono::DateTime<chrono::Utc> = r.get("observed_at");
    let observe_count: i32 = r.get("observe_count");
    let verified_final: String = r.get("verified_against");
    let input = ObserveInput {
        statement: r.get("statement"),
        subject: r.get("subject"),
        project_id: r.get("project_id"),
        project_name: None,
        source_path: r.get("source_path"),
        verified_against: Some(verified_final.clone()),
        confidence: r.get("confidence"),
        created_by,
    };
    let journal = journal_append(&st, &input, "verify", id, &[], "manual-verify").await;

    Json(json!({
        "ok": true,
        "action": "verify",
        "id": id,
        "observed_at": observed_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "observe_count": observe_count,
        "verified_against": verified_final,
        "journal": journal,
    }))
    .into_response()
}

fn validate_move_args(id: i64, subject: Option<&str>) -> Result<(), &'static str> {
    if id <= 0 {
        return Err("fact id must be positive");
    }
    if let Some(s) = subject {
        if s.chars().count() > 200 {
            return Err("subject must be at most 200 characters");
        }
    }
    Ok(())
}

pub async fn agent_fact_move(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: Json<Value>,
) -> Response {
    let ctx = match require_admin(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let subject = body
        .get("subject")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Err(msg) = validate_move_args(id, subject.as_deref()) {
        return bad(msg);
    }
    let created_by = match parse_agent(&body, &ctx.digest) {
        Ok(a) => a,
        Err(r) => return r,
    };

    let (project_id, project_name): (Option<uuid::Uuid>, Option<String>) =
        match body.get("project") {
            Some(Value::String(p)) if !p.trim().is_empty() => {
                let canonical = canonical_project_name(&st.cfg, p);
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
                        log_err("fact move project lookup", &e);
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
                    }
                }
            }
            Some(Value::Null) | Some(Value::String(_)) | None => (None, None),
            Some(_) => return bad("project must be a string or null"),
        };

    let row = match sqlx::query(
        "UPDATE agent_knowledge.facts
         SET project_id = $2,
             subject = COALESCE($3, subject)
         WHERE id = $1 AND invalidated_at IS NULL
         RETURNING statement, subject, project_id, source_path, verified_against, confidence",
    )
    .bind(id)
    .bind(project_id)
    .bind(&subject)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            log_err("fact move", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let Some(r) = row else {
        return missing_or_invalidated(&st, id).await;
    };

    let new_subject: Option<String> = r.get("subject");
    let input = ObserveInput {
        statement: r.get("statement"),
        subject: new_subject.clone(),
        project_id,
        project_name: project_name.clone(),
        source_path: r.get("source_path"),
        verified_against: Some(r.get::<String, _>("verified_against")),
        confidence: r.get("confidence"),
        created_by,
    };
    let note = format!("move->{}", project_name.as_deref().unwrap_or("(global)"));
    let journal = journal_append(&st, &input, "move", id, &[], &note).await;

    Json(json!({
        "ok": true,
        "action": "move",
        "id": id,
        "project": project_name,
        "subject": new_subject,
        "journal": journal,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_retract_args_rejects_self_supersede_and_invalid_ids() {
        assert!(validate_retract_args(10, Some(10), None).is_err());
        assert!(validate_retract_args(0, None, None).is_err());
        assert!(validate_retract_args(10, Some(-1), None).is_err());
        assert!(validate_retract_args(10, Some(12), Some("replaced")).is_ok());
    }

    #[test]
    fn validate_verify_args_enforces_contract_and_bounds() {
        assert!(validate_verify_args(0, None, None).is_err());
        assert!(validate_verify_args(5, Some("shell:bash"), None).is_err());
        assert!(validate_verify_args(5, Some("api:health"), Some(1.5)).is_err());
        assert!(validate_verify_args(5, Some("api:health"), Some(-0.1)).is_err());
        assert_eq!(
            validate_verify_args(5, Some("api:health"), Some(0.95)),
            Ok(Some(0.95))
        );
    }

    #[test]
    fn validate_move_args_rejects_bad_id_and_long_subject() {
        assert!(validate_move_args(0, None).is_err());
        assert!(validate_move_args(-3, Some("ok/slug")).is_err());
        let long = "a".repeat(201);
        assert!(validate_move_args(1, Some(&long)).is_err());
        assert!(validate_move_args(1, Some("area/topic")).is_ok());
        assert!(validate_move_args(1, None).is_ok());
    }
}
