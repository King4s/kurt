// Kurt Brain — shared, access-scoped project memory for AI agents.
//
// Three routes, all under /api/agent/brain and all behind the existing x-api-key auth:
//
//   POST /recall   — what this principal may see, ranked and budgeted
//   POST /capture  — record a statement; candidate until a check promotes it
//   POST /receipt  — read a capture receipt back (lost-response recovery)
//
// The rules live in `kurt-brain-core` and are not re-implemented here: scope policy,
// the ban on client-set verification, idempotency semantics, supersession and the
// recall ordering. This module is the SQL and HTTP shell around them.
//
// Two things are deliberate:
//
// * Scope filtering happens in SQL, before ranking and before the budget is applied.
//   A row the caller may not read must not influence which readable rows come back.
// * A client cannot promote anything. `promote_verified` is not reachable from this
//   router; promotion is curator work.

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::BTreeSet;
use uuid::Uuid;

use kurt_brain_core::{
    payload_fingerprint, resolve_idempotency, select, validate_capture, BrainError, Candidate,
    CapturePayload, CaptureRequest, IdempotencyOutcome, Kind, Principal, Receipt, ReceiptState,
    RecallBudget, Scope, Status,
};

use crate::config::canonical_project_name;
use crate::{err, require_key, AppState};

const DEFAULT_MAX_ITEMS: usize = 8;
const DEFAULT_MAX_CHARS: usize = 6000;
const MAX_CANDIDATE_ROWS: i64 = 500;
const RECEIPT_IN_PROGRESS: &str = "BRAIN_RECEIPT_IN_PROGRESS";

fn bad(code: &str, msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg, "code": code }))).into_response()
}

fn brain_err(e: BrainError) -> Response {
    let status = match e {
        BrainError::ScopeNotAllowed => StatusCode::FORBIDDEN,
        BrainError::IdempotencyConflict => StatusCode::CONFLICT,
        BrainError::VersionConflict { .. } => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(json!({ "error": e.code(), "code": e.code() }))).into_response()
}

fn opt_string(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn usize_field(body: &Value, key: &str, default: usize) -> usize {
    body.get(key)
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

/// The authenticated caller as `kurt-brain-core` sees it. The digest prefix is the
/// stable principal id — not the agent's self-declared name, which a caller controls.
pub(crate) fn principal_for(st: &AppState, ctx: &crate::auth::AgentContext) -> Principal {
    let id = format!("key:{}", &ctx.digest[..ctx.digest.len().min(12)]);
    let projects: BTreeSet<String> = st
        .auth
        .project_names_for(ctx)
        .unwrap_or_default()
        .into_iter()
        .collect();
    Principal { id, projects, admin: ctx.is_admin }
}

struct ResolvedScope {
    project_id: Option<Uuid>,
    private_owner: Option<String>,
    /// The core-level scope, with the canonical project name, for policy and fingerprints.
    scope: Scope,
}

/// Turn the requested scope into database columns, refusing anything the caller may not
/// write. An absent scope is private to the caller — it never widens to a project.
async fn resolve_scope(
    st: &AppState,
    principal: &Principal,
    requested: Option<&Value>,
) -> Result<ResolvedScope, Response> {
    let scope = match requested {
        None | Some(Value::Null) => Scope::Private { owner: principal.id.clone() },
        Some(value) => {
            let kind = value.get("kind").and_then(Value::as_str).unwrap_or("");
            match kind {
                "private" => Scope::Private { owner: principal.id.clone() },
                "project" => {
                    let raw = value.get("name").and_then(Value::as_str).unwrap_or("");
                    let canonical = canonical_project_name(&st.cfg, raw);
                    if canonical.is_empty() {
                        return Err(bad("BRAIN_SCOPE_INVALID", "project name is required"));
                    }
                    Scope::Project { name: canonical }
                }
                _ => return Err(bad("BRAIN_SCOPE_INVALID", "scope kind must be private or project")),
            }
        }
    };

    match &scope {
        Scope::Private { owner } => {
            if !principal.may_write(&scope) {
                return Err(brain_err(BrainError::ScopeNotAllowed));
            }
            Ok(ResolvedScope {
                project_id: None,
                private_owner: Some(owner.clone()),
                scope,
            })
        }
        Scope::Project { name } => {
            if !principal.may_write(&scope) {
                return Err(brain_err(BrainError::ScopeNotAllowed));
            }
            let row = sqlx::query("SELECT id FROM public.agent_projects WHERE name = $1")
                .bind(name)
                .fetch_optional(&st.pool)
                .await
                .map_err(|e| {
                    crate::log_err("brain: project lookup", &e);
                    err(StatusCode::INTERNAL_SERVER_ERROR, "project lookup failed")
                })?;
            match row {
                Some(r) => Ok(ResolvedScope {
                    project_id: Some(r.try_get("id").map_err(scope_read_err)?),
                    private_owner: None,
                    scope,
                }),
                None => Err(err(StatusCode::NOT_FOUND, "project is not registered")),
            }
        }
    }
}

fn scope_read_err(e: sqlx::Error) -> Response {
    crate::log_err("brain: read scope", &e);
    err(StatusCode::INTERNAL_SERVER_ERROR, "scope read failed")
}

// ── POST /api/agent/brain/recall ─────────────────────────────────────────────

pub async fn recall(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let principal = principal_for(&st, &ctx);
    let query = match opt_string(&body, "query") {
        Some(q) => q,
        None => return bad("BRAIN_QUERY_REQUIRED", "query is required"),
    };

    // An explicit project narrows the search; it can never widen it. An explicit private
    // scope means "my private rows plus my projects" — never another principal's private rows.
    let scope_kind = body
        .get("scope")
        .and_then(|s| s.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !scope_kind.is_empty() && scope_kind != "private" && scope_kind != "project" {
        return bad("BRAIN_SCOPE_INVALID", "scope kind must be private or project");
    }
    let narrowed = if scope_kind == "project" {
        let raw = body
            .get("scope")
            .and_then(|s| s.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let canonical = canonical_project_name(&st.cfg, raw);
        if !principal.may_read(&Scope::Project { name: canonical.clone() }) {
            return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
        }
        Some(canonical)
    } else {
        None
    };

    // Admin does NOT get other principals' private rows: private means private, and the
    // admin path only widens project scope. This is the rule the reviewer caught.
    let allowed_ids: Vec<Uuid> = match project_ids_for(&st, &principal).await {
        Ok(ids) => ids,
        Err(r) => return r,
    };

    // Scope filtering in SQL, before ranking and before the budget.
    // A user question is not a substring of the stored claim. Match on its significant
    // words instead: "how does my-app deploy" must find "my-app deploys from app-01".
    let terms = search_terms(&query);

    let rows = sqlx::query(
        r#"
        SELECT bi.id, bi.claim, bi.status, bi.project_id, bi.private_owner,
               bi.version, bi.observed_at, bi.source_ref, p.name AS project_name
        FROM agent_knowledge.brain_items bi
        LEFT JOIN public.agent_projects p ON p.id = bi.project_id
        WHERE bi.status IN ('verified', 'candidate', 'stale')
          AND (
                bi.private_owner = $2
             OR ($1::boolean AND bi.project_id IS NOT NULL)
             OR (NOT $1::boolean AND bi.project_id = ANY($3::uuid[]))
          )
          AND ($4::text IS NULL OR bi.project_id = (SELECT id FROM public.agent_projects WHERE name = $4))
          AND (cardinality($5::text[]) = 0 OR EXISTS (
                SELECT 1 FROM unnest($5::text[]) AS term
                WHERE bi.claim ILIKE '%' || term || '%'
          ))
        ORDER BY bi.observed_at DESC
        LIMIT $6
        "#,
    )
    .bind(principal.admin)
    .bind(&principal.id)
    .bind(&allowed_ids)
    .bind(&narrowed)
    .bind(&terms)
    .bind(MAX_CANDIDATE_ROWS)
    .fetch_all(&st.pool)
    .await;

    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            crate::log_err("brain: recall", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "recall failed");
        }
    };

    let mut candidates = Vec::with_capacity(rows.len());
    for row in rows {
        let status: String = match row.try_get("status") {
            Ok(v) => v,
            Err(e) => return scope_read_err(e),
        };
        let scope = match scope_of_row(&row) {
            Ok(s) => s,
            Err(r) => return r,
        };
        let id = match row.try_get::<i64, _>("id") {
            Ok(v) => v,
            Err(e) => return scope_read_err(e),
        };
        let claim = match row.try_get("claim") {
            Ok(v) => v,
            Err(e) => return scope_read_err(e),
        };
        let version = match row.try_get::<i32, _>("version") {
            Ok(v) => v,
            Err(e) => return scope_read_err(e),
        };
        candidates.push(Candidate {
            id: id.to_string(),
            claim,
            status: parse_status(&status).unwrap_or(Status::Candidate),
            scope,
            version: version as u32,
            observed_at: row
                .try_get::<chrono::DateTime<chrono::Utc>, _>("observed_at")
                .map(|t| t.timestamp())
                .unwrap_or(0),
            source_ref: row.try_get("source_ref").ok(),
            supersedes_id: None,
        });
    }

    let include_facts = body
        .get("include_facts")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let budget = RecallBudget {
        max_items: usize_field(&body, "max_items", DEFAULT_MAX_ITEMS),
        max_chars: usize_field(&body, "max_chars", DEFAULT_MAX_CHARS),
    };
    if include_facts {
        let fact_limit = (budget.max_items as i64).clamp(4, 32);
        let fact_cands = crate::brain_facts::recall_fact_candidates(
            &st,
            &principal,
            &allowed_ids,
            narrowed.as_deref(),
            &query,
            &terms,
            fact_limit,
        )
        .await;
        candidates.extend(fact_cands);
    }
    let page = select(&principal, &candidates, budget);

    Json(json!({
        "items": page.items.iter().map(|i| json!({
            "id": i.id,
            "claim": i.claim,
            "status": status_str(i.status),
            "scope": i.scope_label,
            "version": i.version,
            "source_ref": i.source_ref,
            "observed_at": i.observed_at,
            "stale": i.stale,
        })).collect::<Vec<_>>(),
        "truncated": page.truncated,
        "snapshot_version": page.snapshot_version,
    }))
    .into_response()
}

fn scope_of_row(row: &sqlx::postgres::PgRow) -> Result<Scope, Response> {
    let project_id: Option<Uuid> = row.try_get("project_id").map_err(scope_read_err)?;
    let private_owner: Option<String> = row.try_get("private_owner").map_err(scope_read_err)?;
    match (project_id, private_owner) {
        (None, Some(owner)) => Ok(Scope::Private { owner }),
        (Some(_), None) => {
            // The canonical name is needed for the in-memory policy check; the id alone is
            // enough to know it is a project row, and `may_read` matches on the name.
            let name: String = row.try_get("project_name").unwrap_or_default();
            Ok(Scope::Project { name })
        }
        _ => Err(scope_read_err(sqlx::Error::Protocol("brain row has an invalid scope".into()))),
    }
}

async fn project_ids_for(st: &AppState, principal: &Principal) -> Result<Vec<Uuid>, Response> {
    let names: Vec<String> = principal.projects.iter().cloned().collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query("SELECT id FROM public.agent_projects WHERE name = ANY($1)")
        .bind(&names)
        .fetch_all(&st.pool)
        .await
        .map_err(|e| {
            crate::log_err("brain: project ids", &e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "project lookup failed")
        })?;
    Ok(rows.iter().filter_map(|r| r.try_get::<Uuid, _>("id").ok()).collect())
}

/// Split a question into significant lowercase terms for the claim match.
///
/// Deliberately simple: the point is that a natural question reaches a stored claim at all,
/// not that this replaces Kurt's embedding search. Short words and punctuation are dropped so
/// "how does my-app deploy" does not match every row on "how".
fn search_terms(query: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "does", "did", "was", "were", "how", "what", "when", "where",
        "which", "who", "why", "with", "from", "that", "this", "there", "here", "are", "is",
        "it", "on", "in", "to", "of", "a", "an", "do", "can", "should", "would", "could",
        "about", "into", "over", "under", "has", "have", "had", "be", "been", "being",
    ];
    let mut terms: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .map(|w| w.to_lowercase())
        .filter(|w| w.chars().count() >= 3 && !STOP.contains(&w.as_str()))
        .collect();
    terms.sort();
    terms.dedup();
    terms.truncate(8);
    terms
}

fn parse_status(s: &str) -> Option<Status> {
    match s {
        "candidate" => Some(Status::Candidate),
        "verified" => Some(Status::Verified),
        "stale" => Some(Status::Stale),
        "superseded" => Some(Status::Superseded),
        "rejected" => Some(Status::Rejected),
        _ => None,
    }
}

fn status_str(s: Status) -> &'static str {
    match s {
        Status::Candidate => "candidate",
        Status::Verified => "verified",
        Status::Stale => "stale",
        Status::Superseded => "superseded",
        Status::Rejected => "rejected",
    }
}

fn parse_kind(s: &str) -> Option<Kind> {
    match s {
        "user_decision" => Some(Kind::UserDecision),
        "observed_fact" => Some(Kind::ObservedFact),
        "proposal" => Some(Kind::Proposal),
        _ => None,
    }
}

fn kind_str(k: Kind) -> &'static str {
    match k {
        Kind::UserDecision => "user_decision",
        Kind::ObservedFact => "observed_fact",
        Kind::Proposal => "proposal",
    }
}

// ── POST /api/agent/brain/capture ────────────────────────────────────────────

pub async fn capture(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let principal = principal_for(&st, &ctx);

    let kind = match opt_string(&body, "kind").as_deref().and_then(parse_kind) {
        Some(k) => k,
        None => return bad("BRAIN_KIND_INVALID", "kind must be user_decision, observed_fact or proposal"),
    };
    let claim = opt_string(&body, "claim").unwrap_or_default();
    let idempotency_key = match opt_string(&body, "idempotency_key") {
        Some(k) if k.chars().count() <= 200 => k,
        _ => return bad("BRAIN_IDEMPOTENCY_KEY_REQUIRED", "idempotency_key is required (max 200 chars)"),
    };

    let requested_status = match body.get("status") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match parse_status(raw) {
            Some(s) => Some(s),
            None => {
                return bad(
                    "BRAIN_STATUS_INVALID",
                    "status must be one of candidate, verified, stale, superseded, rejected",
                )
            }
        },
        Some(_) => return bad("BRAIN_STATUS_INVALID", "status must be a string"),
    };

    let validated = match validate_capture(
        &principal,
        CaptureRequest {
            kind,
            claim,
            scope: None,
            evidence_ref: opt_string(&body, "evidence_ref"),
            source_ref: opt_string(&body, "source_ref"),
            // Pass the client's claim through instead of dropping it: the core must be the
            // thing that refuses it, and the caller must see why.
            requested_status,
        },
    ) {
        Ok(v) => v,
        Err(e) => return brain_err(e),
    };

    let scope = match resolve_scope(&st, &principal, body.get("scope")).await {
        Ok(s) => s,
        Err(r) => return r,
    };

    // Re-validate against the resolved scope: request validation ran on the default scope.
    let validated = kurt_brain_core::ValidatedCapture { scope: scope.scope.clone(), ..validated };

    let payload = CapturePayload::from(&validated);
    let fingerprint = payload_fingerprint(&payload);

    let existing = sqlx::query(
        "SELECT idempotency_key, fingerprint, state, item_id, version FROM agent_knowledge.brain_receipts WHERE principal = $1 AND idempotency_key = $2",
    )
    .bind(&principal.id)
    .bind(&idempotency_key)
    .fetch_optional(&st.pool)
    .await;
    let existing: Option<Receipt> = match existing {
        Ok(row) => match row {
            Some(r) => {
                let state_text: String = r.try_get("state").unwrap_or_default();
                let state = match state_text.as_str() {
                    "pending" => ReceiptState::Pending,
                    "applied" => ReceiptState::Applied,
                    "conflicted" => ReceiptState::Conflicted,
                    "rejected" => ReceiptState::Rejected,
                    other => {
                        crate::log_err("brain: receipt state", &sqlx::Error::Protocol(other.into()));
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "receipt state invalid");
                    }
                };
                Some(Receipt {
                    idempotency_key: r.try_get::<String, _>("idempotency_key").unwrap_or_default(),
                    fingerprint: r.try_get::<String, _>("fingerprint").unwrap_or_default(),
                    state,
                    item_id: r.try_get::<Option<i64>, _>("item_id").ok().flatten().map(|i| i.to_string()),
                    version: r.try_get::<i32, _>("version").unwrap_or(1) as u32,
                })
            }
            None => None,
        },
        Err(e) => {
            crate::log_err("brain: receipt lookup", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "receipt lookup failed");
        }
    };

    // A reservation that has not committed yet is not a replay: read-back would be a lie.
    if matches!(existing.as_ref().map(|r| r.state), Some(ReceiptState::Pending)) {
        return (StatusCode::CONFLICT, Json(json!({
            "error": "capture with this key is in progress; retry",
            "code": RECEIPT_IN_PROGRESS,
        }))).into_response();
    }

    match resolve_idempotency(&idempotency_key, &payload, existing.as_ref()) {
        Ok(IdempotencyOutcome::Fresh) => {}
        Ok(IdempotencyOutcome::Replayed(receipt)) => {
            return Json(json!({
                "receipt_id": idempotency_key,
                "item_id": receipt.item_id,
                "status": status_str(validated.status),
                "version": receipt.version,
                "replayed": true,
            }))
            .into_response();
        }
        Ok(IdempotencyOutcome::Conflicted(_)) => {
            return (StatusCode::CONFLICT, Json(json!({
                "error": "idempotency key was used with a different payload",
                "code": "BRAIN_IDEMPOTENCY_CONFLICT",
            }))).into_response();
        }
        Err(e) => return brain_err(e),
    }

    let mut tx = match st.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            crate::log_err("brain: capture begin", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "capture failed");
        }
    };

    // Reserve the key first so two concurrent captures cannot both insert an item.
    let reserved = sqlx::query(
        r#"
        INSERT INTO agent_knowledge.brain_receipts (principal, idempotency_key, fingerprint, state)
        VALUES ($1, $2, $3, 'pending')
        ON CONFLICT (principal, idempotency_key) DO NOTHING
        RETURNING idempotency_key
        "#,
    )
    .bind(&principal.id)
    .bind(&idempotency_key)
    .bind(&fingerprint)
    .fetch_optional(&mut *tx)
    .await;

    match reserved {
        Ok(Some(_)) => {}
        Ok(None) => {
            let _ = tx.rollback().await;
            return (StatusCode::CONFLICT, Json(json!({
                "error": "capture with this key is in progress; retry",
                "code": RECEIPT_IN_PROGRESS,
            }))).into_response();
        }
        Err(e) => {
            crate::log_err("brain: receipt reserve", &e);
            let _ = tx.rollback().await;
            return err(StatusCode::INTERNAL_SERVER_ERROR, "capture failed");
        }
    }

    let inserted = sqlx::query(
        r#"
        INSERT INTO agent_knowledge.brain_items
            (claim, kind, status, project_id, private_owner, evidence_ref, source_ref, created_by)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        RETURNING id, version
        "#,
    )
    .bind(&validated.claim)
    .bind(kind_str(validated.kind))
    .bind(status_str(validated.status))
    .bind(scope.project_id)
    .bind(&scope.private_owner)
    .bind(&validated.evidence_ref)
    .bind(&validated.source_ref)
    .bind(&principal.id)
    .fetch_one(&mut *tx)
    .await;

    let (item_id, version) = match inserted {
        Ok(row) => (
            row.try_get::<i64, _>("id").unwrap_or_default(),
            row.try_get::<i32, _>("version").unwrap_or(1),
        ),
        Err(e) => {
            crate::log_err("brain: item insert", &e);
            let _ = tx.rollback().await;
            return err(StatusCode::INTERNAL_SERVER_ERROR, "capture failed");
        }
    };

    let updated = sqlx::query(
        "UPDATE agent_knowledge.brain_receipts SET state = 'applied', item_id = $3, version = $4 WHERE principal = $1 AND idempotency_key = $2",
    )
    .bind(&principal.id)
    .bind(&idempotency_key)
    .bind(item_id)
    .bind(version)
    .execute(&mut *tx)
    .await;

    if let Err(e) = updated {
        crate::log_err("brain: receipt finalise", &e);
        let _ = tx.rollback().await;
        return err(StatusCode::INTERNAL_SERVER_ERROR, "capture failed");
    }

    if let Err(e) = tx.commit().await {
        crate::log_err("brain: capture commit", &e);
        return err(StatusCode::INTERNAL_SERVER_ERROR, "capture failed");
    }

    Json(json!({
        "receipt_id": idempotency_key,
        "item_id": item_id,
        "status": status_str(validated.status),
        "version": version,
        "replayed": false,
    }))
    .into_response()
}

// ── POST /api/agent/brain/receipt ────────────────────────────────────────────

pub async fn receipt(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let principal = principal_for(&st, &ctx);
    let key = match opt_string(&body, "receipt_id") {
        Some(k) => k,
        None => return bad("BRAIN_RECEIPT_ID_REQUIRED", "receipt_id is required"),
    };

    let row = sqlx::query(
        r#"
        SELECT r.state, r.item_id, r.version, i.claim, i.status,
               i.project_id, i.private_owner, p.name AS project_name
        FROM agent_knowledge.brain_receipts r
        LEFT JOIN agent_knowledge.brain_items i ON i.id = r.item_id
        LEFT JOIN public.agent_projects p ON p.id = i.project_id
        WHERE r.principal = $1 AND r.idempotency_key = $2
        "#,
    )
    .bind(&principal.id)
    .bind(&key)
    .fetch_optional(&st.pool)
    .await;

    match row {
        Ok(Some(row)) => {
            // Authorise against the item's CURRENT scope, not who created it: a principal
            // whose project grant was revoked must lose access to the receipt too.
            let project_id: Option<Uuid> = row.try_get("project_id").unwrap_or(None);
            let private_owner: Option<String> = row.try_get("private_owner").unwrap_or(None);
            let project_name: Option<String> = row.try_get("project_name").unwrap_or(None);
            let authorised = match (project_id, private_owner) {
                (None, None) => true, // receipt without an item (still pending)
                (Some(_), None) => project_name
                    .map(|name| principal.may_read(&Scope::Project { name }))
                    .unwrap_or(false),
                (None, Some(owner)) => principal.may_read(&Scope::Private { owner }),
                _ => false,
            };
            if !authorised {
                return err(StatusCode::NOT_FOUND, "receipt not found");
            }
            Json(json!({
                "receipt_id": key,
                "state": row.try_get::<String, _>("state").unwrap_or_else(|_| "unknown".into()),
                "item_id": row.try_get::<Option<i64>, _>("item_id").ok().flatten(),
                "version": row.try_get::<i32, _>("version").unwrap_or(1),
                "claim": row.try_get::<Option<String>, _>("claim").ok().flatten(),
                "status": row.try_get::<Option<String>, _>("status").ok().flatten(),
            }))
            .into_response()
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "receipt not found"),
        Err(e) => {
            crate::log_err("brain: receipt read", &e);
            err(StatusCode::INTERNAL_SERVER_ERROR, "receipt read failed")
        }
    }
}
