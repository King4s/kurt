// Self-learning digest extractor:
//   POST /api/agent/digest  (any valid key; project-scoped for non-admin)
//
// Extracts concise, durable technical facts from a session summary, PR note, or
// diff excerpt via the configured LLM gateway and captures them idempotently as
// `status='candidate'` rows in `agent_knowledge.brain_items` for human review.

use crate::config::canonical_project_name;
use crate::{call_deepseek_detailed, err, log_err, require_key, AppState};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

const MAX_DIGEST_TEXT_CHARS: usize = 24_000;
const DEFAULT_MAX_CANDIDATES: usize = 3;
const HARD_MAX_CANDIDATES: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DigestCandidate {
    pub(crate) claim: String,
    pub(crate) subject: Option<String>,
    pub(crate) evidence_ref: Option<String>,
}

/// Deterministic idempotency fingerprint for a digested candidate claim.
pub(crate) fn digest_fingerprint(project: Option<&str>, claim: &str) -> String {
    let mut h = Sha256::new();
    h.update(project.unwrap_or("global").trim().to_lowercase().as_bytes());
    h.update(b"\0");
    h.update(claim.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase().as_bytes());
    let hex = hex::encode(h.finalize());
    format!("digest:{}", &hex[..24])
}

/// Parses LLM JSON output (`{"candidates":[...]}` or bare array) into bounded candidates.
pub(crate) fn parse_digest_candidates(raw: &str, max_candidates: usize) -> Vec<DigestCandidate> {
    let cap = max_candidates.clamp(1, HARD_MAX_CANDIDATES);
    let trimmed = raw
        .trim()
        .strip_prefix("```json")
        .or_else(|| raw.trim().strip_prefix("```"))
        .map(|s| s.trim().strip_suffix("```").unwrap_or(s).trim())
        .unwrap_or_else(|| raw.trim());

    let parsed: Option<Value> = serde_json::from_str(trimmed).ok().or_else(|| {
        let s = trimmed.find('{')?;
        let e = trimmed.rfind('}')?;
        serde_json::from_str(&trimmed[s..=e]).ok()
    });
    let arr = match parsed {
        Some(Value::Array(a)) => a,
        Some(Value::Object(mut m)) => m
            .remove("candidates")
            .and_then(|v| match v {
                Value::Array(a) => Some(a),
                _ => None,
            })
            .unwrap_or_default(),
        _ => return Vec::new(),
    };

    let mut out = Vec::new();
    for item in arr {
        let claim = item
            .get("claim")
            .or_else(|| item.get("statement"))
            .and_then(Value::as_str)
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let len = claim.chars().count();
        if !(10..=500).contains(&len) {
            continue;
        }
        let subject = item
            .get("subject")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 160)
            .map(String::from);
        let evidence_ref = item
            .get("evidence_ref")
            .or_else(|| item.get("source"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 240)
            .map(String::from);
        out.push(DigestCandidate {
            claim,
            subject,
            evidence_ref,
        });
        if out.len() >= cap {
            break;
        }
    }
    out
}

async fn extract_candidates(
    st: &AppState,
    text: &str,
    project_name: Option<&str>,
    max_candidates: usize,
) -> Result<Vec<DigestCandidate>, String> {
    let system = "Extract durable, verifiable technical facts or architectural decisions from engineering notes. Skip greetings, TODO wishes, and secrets/tokens/IPs. Return ONLY JSON: {\"candidates\":[{\"claim\":\"...\",\"subject\":\"area/slug\",\"evidence_ref\":\"...\"}]}. If nothing durable exists, return {\"candidates\":[]}.";
    let user = format!(
        "Project: {}\nMax candidates: {max_candidates}\n\nText:\n{}",
        project_name.unwrap_or("(unspecified)"),
        text.chars().take(MAX_DIGEST_TEXT_CHARS).collect::<String>()
    );
    let answer = call_deepseek_detailed(st, system, &user)
        .await
        .map_err(|e| e.message())?;
    Ok(parse_digest_candidates(&answer, max_candidates))
}

async fn insert_candidate_idempotent(
    st: &AppState,
    principal_id: &str,
    project_id: Option<Uuid>,
    private_owner: Option<&str>,
    project_name: Option<&str>,
    source_ref: Option<&str>,
    cand: &DigestCandidate,
) -> Result<Option<i64>, sqlx::Error> {
    let key = digest_fingerprint(project_name, &cand.claim);
    let mut tx = st.pool.begin().await?;
    let reserved = sqlx::query(
        "INSERT INTO agent_knowledge.brain_receipts (principal, idempotency_key, fingerprint, state)
         VALUES ($1, $2, $3, 'pending')
         ON CONFLICT (principal, idempotency_key) DO NOTHING
         RETURNING idempotency_key",
    )
    .bind(principal_id)
    .bind(&key)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    if reserved.is_none() {
        tx.rollback().await?;
        return Ok(None);
    }

    let claim = match cand.subject.as_deref() {
        Some(subj) => format!("[{subj}] {}", cand.claim),
        None => cand.claim.clone(),
    };
    let row = sqlx::query(
        "INSERT INTO agent_knowledge.brain_items
             (claim, kind, status, project_id, private_owner, evidence_ref, source_ref, created_by)
         VALUES ($1, 'observed_fact', 'candidate', $2, $3, $4, $5, $6)
         RETURNING id, version",
    )
    .bind(&claim)
    .bind(project_id)
    .bind(private_owner)
    .bind(&cand.evidence_ref)
    .bind(source_ref)
    .bind(principal_id)
    .fetch_one(&mut *tx)
    .await?;
    let item_id: i64 = row.get("id");
    let version: i32 = row.get("version");

    sqlx::query(
        "UPDATE agent_knowledge.brain_receipts
         SET state = 'applied', item_id = $3, version = $4
         WHERE principal = $1 AND idempotency_key = $2",
    )
    .bind(principal_id)
    .bind(&key)
    .bind(item_id)
    .bind(version)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(item_id))
}

pub async fn agent_digest(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if text.is_empty() || text.chars().count() > MAX_DIGEST_TEXT_CHARS {
        return err(
            StatusCode::BAD_REQUEST,
            "text is required and must be at most 24000 characters",
        );
    }
    let dry_run = body.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let max_candidates = body
        .get("max_candidates")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MAX_CANDIDATES)
        .clamp(1, HARD_MAX_CANDIDATES);
    let source_ref = body
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (project_id, project_name): (Option<Uuid>, Option<String>) =
        match body.get("project").and_then(Value::as_str) {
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
                    Ok(None) => return err(StatusCode::BAD_REQUEST, "project is not registered"),
                    Err(e) => {
                        log_err("digest project lookup", &e);
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
                    }
                }
            }
            _ => (None, None),
        };

    let candidates = match extract_candidates(&st, text, project_name.as_deref(), max_candidates).await {
        Ok(c) => c,
        Err(msg) => {
            log_err("digest extract", &msg);
            return err(StatusCode::BAD_GATEWAY, &msg);
        }
    };

    let principal_id = format!("key:{}", &ctx.digest[..ctx.digest.len().min(12)]);
    let private_owner = if project_id.is_none() {
        Some(principal_id.as_str())
    } else {
        None
    };

    let mut captured = 0usize;
    let mut skipped_duplicate = 0usize;
    let mut out_items = Vec::with_capacity(candidates.len());
    for c in &candidates {
        let mut item_id: Option<i64> = None;
        let mut status = "preview";
        if !dry_run {
            match insert_candidate_idempotent(
                &st,
                &principal_id,
                project_id,
                private_owner,
                project_name.as_deref(),
                source_ref,
                c,
            )
            .await
            {
                Ok(Some(id)) => {
                    captured += 1;
                    item_id = Some(id);
                    status = "candidate";
                }
                Ok(None) => {
                    skipped_duplicate += 1;
                    status = "duplicate";
                }
                Err(e) => {
                    log_err("digest insert", &e);
                    status = "error";
                }
            }
        }
        out_items.push(json!({
            "id": item_id,
            "status": status,
            "subject": c.subject,
            "claim": c.claim,
            "evidence_ref": c.evidence_ref,
        }));
    }

    Json(json!({
        "ok": true,
        "dry_run": dry_run,
        "project": project_name,
        "extracted": candidates.len(),
        "captured": captured,
        "skipped_duplicate": skipped_duplicate,
        "candidates": out_items,
    }))
    .into_response()
}

/// Best-effort background digest fired on `POST /api/agent/sessions/end`.
pub(crate) async fn digest_session_summary(
    st: AppState,
    principal_id: String,
    project_id: Option<Uuid>,
    project_name: Option<String>,
    session_id: String,
    summary: String,
) {
    let candidates = match extract_candidates(&st, &summary, project_name.as_deref(), 2).await {
        Ok(c) => c,
        Err(e) => {
            log_err("session auto-digest", &e);
            return;
        }
    };
    let source = format!("session:{session_id}");
    let private_owner = if project_id.is_none() {
        Some(principal_id.as_str())
    } else {
        None
    };
    for c in &candidates {
        if let Err(e) = insert_candidate_idempotent(
            &st,
            &principal_id,
            project_id,
            private_owner,
            project_name.as_deref(),
            Some(&source),
            c,
        )
        .await
        {
            log_err("session auto-digest insert", &e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_digest_candidates_handles_fences_and_caps() {
        let raw = "```json\n{\"candidates\":[{\"claim\":\"Primary DB uses Postgres 16 with shared_buffers 1GB.\",\"subject\":\"infra/db/pg\"},{\"claim\":\"tiny\"},{\"claim\":\"Search cache stores 256 query embeddings for 300s.\",\"evidence_ref\":\"embed.rs\"},{\"claim\":\"Extra item that exceeds cap of two items.\"}]}\n```";
        let got = parse_digest_candidates(raw, 2);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].subject.as_deref(), Some("infra/db/pg"));
        assert_eq!(got[1].evidence_ref.as_deref(), Some("embed.rs"));
    }

    #[test]
    fn digest_fingerprint_is_case_and_whitespace_insensitive() {
        assert_eq!(
            digest_fingerprint(Some("Kurt"), "Cache stores  256 entries"),
            digest_fingerprint(Some("kurt"), "cache stores 256 entries")
        );
    }
}
