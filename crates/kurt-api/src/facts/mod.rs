// Fase 3 — bi-temporal verified facts (agent_knowledge.facts, migration 0004).
//
// POST /api/agent/observe  (admin)  — observe a fact; mem0-style reconciliation
//   against active facts: exact-match fast path -> noop (re-verify, bumps
//   observed_at + observe_count), else candidate lookup (subject leg + cosine
//   leg over the partial HNSW index) and ONE DeepSeek call deciding
//   add | supersede | noop. Fail-open contract: a fact is NEVER lost — any LLM
//   error / unparseable or invalid answer degrades to a plain add.
// POST /api/agent/facts    (any key) — read/search facts. Admin sees all;
//   non-admin keys see only facts whose project_id is in their
//   AGENT_API_KEY_PROJECTS allowlist (project_id NULL = admin-only).
//
// Journal: every observe outcome is appended (best-effort, AFTER commit, never
// fails the request) to a monthly markdown journal under the write root
// (knowledge/kurt/facts-journal-YYYY-MM.md) using the same atomic write as the
// write path, then ingested so journal entries are searchable via Kurt.

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::auth::AgentContext;
use crate::{
    atomic_write, call_deepseek_detailed, err, log_err, require_admin, require_key, AppState,
    DeepSeekError,
};
use crate::config::canonical_project_name;
use crate::embed;
use crate::ingest;

const STALE_INTERVAL: &str = "30 days";
/// Cosine-distance cutoff for the candidate leg (start value for e5-small;
/// tune on stage).
const CANDIDATE_MAX_DISTANCE: f64 = 0.30;
const CANDIDATE_LIMIT: i64 = 8;
const CANDIDATE_CAP: usize = 12;

fn bad(msg: &str) -> Response {
    err(StatusCode::BAD_REQUEST, msg)
}

/// verified_against contract: ^(file|container|db|api|manual)(:.+)?$
fn valid_verified_against(v: &str) -> bool {
    let (kind, detail) = match v.split_once(':') {
        Some((k, d)) => (k, Some(d)),
        None => (v, None),
    };
    matches!(kind, "file" | "container" | "db" | "api" | "manual")
        && detail.is_none_or(|d| !d.is_empty())
}

// pub(crate): forge_hook.rs builds one directly (webhook facts bypass HTTP).
pub(crate) struct ObserveInput {
    pub(crate) statement: String,
    pub(crate) subject: Option<String>,
    pub(crate) project_id: Option<uuid::Uuid>,
    pub(crate) project_name: Option<String>,
    pub(crate) source_path: Option<String>,
    /// Some only when the caller explicitly passed verified_against (so a noop
    /// re-verification does not clobber e.g. "container:x" with the default).
    pub(crate) verified_against: Option<String>,
    pub(crate) confidence: Option<f32>,
    pub(crate) created_by: String,
}

async fn parse_observe_input(
    st: &AppState,
    body: &Value,
    key_digest: &str,
) -> Result<ObserveInput, Response> {
    let statement = body
        .get("statement")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if statement.is_empty() || statement.chars().count() > 1000 {
        return Err(bad("statement is required and must be at most 1000 characters"));
    }
    let subject = match body.get("subject").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => {
            let s = s.trim().to_string();
            if s.chars().count() > 200 {
                return Err(bad("subject must be at most 200 characters"));
            }
            Some(s)
        }
        _ => None,
    };
    let (project_id, project_name) = match body.get("project").and_then(|v| v.as_str()) {
        Some(p) if !p.trim().is_empty() => {
            let canonical = canonical_project_name(&st.cfg, p);
            let row = sqlx::query(
                "SELECT id, name FROM agent_projects WHERE name = $1 OR lower(name) = lower($1)
                 ORDER BY (name = $1) DESC LIMIT 1",
            )
            .bind(&canonical)
            .fetch_optional(&st.pool)
            .await
            .map_err(|e| {
                log_err("observe project lookup", &e);
                err(StatusCode::INTERNAL_SERVER_ERROR, "database error")
            })?;
            match row {
                Some(r) => (Some(r.get::<uuid::Uuid, _>("id")), Some(r.get::<String, _>("name"))),
                None => return Err(bad("project is not registered")),
            }
        }
        _ => (None, None),
    };
    let source_path = body
        .get("source")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let verified_against = match body.get("verified_against").and_then(|v| v.as_str()) {
        Some(v) => {
            let v = v.trim().to_string();
            if !valid_verified_against(&v) {
                return Err(bad(
                    "verified_against must match <kind>[:detail] with kind in file|container|db|api|manual",
                ));
            }
            Some(v)
        }
        None => None,
    };
    let confidence = match body.get("confidence") {
        Some(Value::Null) | None => None,
        Some(v) => match v.as_f64() {
            Some(c) if (0.0..=1.0).contains(&c) => Some(c as f32),
            _ => return Err(bad("confidence must be a number between 0 and 1")),
        },
    };
    let created_by = match body.get("agent").and_then(|v| v.as_str()) {
        Some(a) if !a.trim().is_empty() => {
            let a = a.trim().to_string();
            if a.chars().count() > 64 {
                return Err(bad("agent must be at most 64 characters"));
            }
            a
        }
        _ => format!("key:{}", &key_digest[..12.min(key_digest.len())]),
    };
    Ok(ObserveInput {
        statement,
        subject,
        project_id,
        project_name,
        source_path,
        verified_against,
        confidence,
        created_by,
    })
}

struct Candidate {
    id: i64,
    statement: String,
    subject: Option<String>,
    observed_at: chrono::DateTime<chrono::Utc>,
    verified_against: String,
}

fn candidate_from_row(r: &sqlx::postgres::PgRow) -> Candidate {
    Candidate {
        id: r.get("id"),
        statement: r.get("statement"),
        subject: r.get("subject"),
        observed_at: r.get("observed_at"),
        verified_against: r.get("verified_against"),
    }
}

/// Candidate facts for reconciliation: subject leg (always included when a
/// subject is given, regardless of vector distance) + cosine leg over active
/// facts; dedup by id, capped at CANDIDATE_CAP.
async fn find_candidates(
    st: &AppState,
    subject: Option<&str>,
    query_emb: Option<&[f32]>,
) -> Result<Vec<Candidate>, sqlx::Error> {
    let mut out: Vec<Candidate> = Vec::new();
    if let Some(subj) = subject {
        let rows = sqlx::query(
            "SELECT id, statement, subject, observed_at, verified_against
             FROM agent_knowledge.facts
             WHERE invalidated_at IS NULL AND subject IS NOT DISTINCT FROM $1
             ORDER BY observed_at DESC LIMIT $2",
        )
        .bind(subj)
        .bind(CANDIDATE_LIMIT)
        .fetch_all(&st.pool)
        .await?;
        out.extend(rows.iter().map(candidate_from_row));
    }
    if let Some(emb) = query_emb {
        // Same query-side HNSW GUCs as scope.rs: without iterative_scan a
        // filtered scan can silently empty the leg.
        let mut tx = st.pool.begin().await?;
        sqlx::query("SET LOCAL hnsw.ef_search = 100").execute(&mut *tx).await?;
        sqlx::query("SET LOCAL hnsw.iterative_scan = 'relaxed_order'").execute(&mut *tx).await?;
        let rows = sqlx::query(
            "SELECT id, statement, subject, observed_at, verified_against
             FROM agent_knowledge.facts
             WHERE invalidated_at IS NULL AND embedding IS NOT NULL
               AND (embedding <=> $1::vector) < $2
             ORDER BY embedding <=> $1::vector LIMIT $3",
        )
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Add,
    Noop { target: i64 },
    Supersede { ids: Vec<i64> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReconcileSkip {
    pub(crate) reason: &'static str,
    pub(crate) retryable: bool,
}

impl ReconcileSkip {
    pub(crate) const fn no_embedding_or_subject() -> Self {
        Self { reason: "no_embedding_or_subject", retryable: false }
    }
    pub(crate) const fn no_candidates() -> Self {
        Self { reason: "no_candidates", retryable: false }
    }
    pub(crate) const fn candidate_lookup_error() -> Self {
        Self { reason: "candidate_lookup_error", retryable: true }
    }
    pub(crate) const fn llm_unconfigured() -> Self {
        Self { reason: "llm_unconfigured", retryable: false }
    }
    pub(crate) const fn llm_timeout() -> Self {
        Self { reason: "llm_timeout", retryable: true }
    }
    pub(crate) const fn llm_transport_error() -> Self {
        Self { reason: "llm_transport_error", retryable: true }
    }
    pub(crate) const fn llm_http_error(status: u16) -> Self {
        Self { reason: "llm_http_error", retryable: status == 429 || status >= 500 }
    }
    pub(crate) const fn llm_invalid_json() -> Self {
        Self { reason: "llm_invalid_json", retryable: true }
    }
    pub(crate) const fn llm_invalid_decision() -> Self {
        Self { reason: "llm_invalid_decision", retryable: true }
    }
    pub(crate) const fn concurrent_invalidation() -> Self {
        Self { reason: "concurrent_invalidation", retryable: true }
    }
}

pub(crate) fn observe_response_json(
    action: &str,
    id: i64,
    superseded: &[i64],
    reconciliation: &str,
    skip: Option<&ReconcileSkip>,
    journal: bool,
) -> Value {
    observe_response_json_with_warnings(action, id, superseded, reconciliation, skip, journal, &[])
}

pub(crate) fn observe_response_json_with_warnings(
    action: &str,
    id: i64,
    superseded: &[i64],
    reconciliation: &str,
    skip: Option<&ReconcileSkip>,
    journal: bool,
    warnings: &[String],
) -> Value {
    json!({
        "ok": true,
        "persisted": true,
        "action": action,
        "id": id,
        "superseded": superseded,
        "reconciliation": reconciliation,
        "reconciliation_skip_reason": skip.map(|s| s.reason),
        "reconciliation_retryable": skip.map(|s| s.retryable).unwrap_or(false),
        "journal": journal,
        "warnings": warnings,
    })
}

pub(crate) fn parse_reconcile_decision(
    answer: &str,
    candidate_ids: &[i64],
) -> Result<Decision, ReconcileSkip> {
    let parsed: Value = serde_json::from_str(answer)
        .ok()
        .or_else(|| {
            let (s, e) = (answer.find('{')?, answer.rfind('}')?);
            serde_json::from_str(&answer[s..=e]).ok()
        })
        .ok_or_else(ReconcileSkip::llm_invalid_json)?;
    let known = |id: i64| candidate_ids.contains(&id);
    match parsed.get("action").and_then(|a| a.as_str()) {
        Some("add") => Ok(Decision::Add),
        Some("noop") => {
            let target = parsed
                .get("target")
                .and_then(|t| t.as_i64())
                .ok_or_else(ReconcileSkip::llm_invalid_decision)?;
            if known(target) {
                Ok(Decision::Noop { target })
            } else {
                Err(ReconcileSkip::llm_invalid_decision())
            }
        }
        Some("supersede") => {
            let arr = parsed
                .get("supersedes")
                .and_then(|s| s.as_array())
                .ok_or_else(ReconcileSkip::llm_invalid_decision)?;
            let mut ids: Vec<i64> = Vec::new();
            for v in arr {
                let id = v.as_i64().ok_or_else(ReconcileSkip::llm_invalid_decision)?;
                if !known(id) {
                    return Err(ReconcileSkip::llm_invalid_decision());
                }
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            if ids.is_empty() {
                Err(ReconcileSkip::llm_invalid_decision())
            } else {
                Ok(Decision::Supersede { ids })
            }
        }
        _ => Err(ReconcileSkip::llm_invalid_decision()),
    }
}

/// ONE DeepSeek call deciding add|supersede|noop. Any error, unparseable JSON,
/// or answer referencing ids outside the candidate list returns a typed
/// ReconcileSkip (caller fail-opens to add — a fact is never lost).
async fn reconcile_llm(
    st: &AppState,
    statement: &str,
    subject: Option<&str>,
    candidates: &[Candidate],
) -> Result<Decision, ReconcileSkip> {
    let listing = candidates
        .iter()
        .map(|c| {
            let subj = c.subject.as_deref().unwrap_or("(none)");
            format!(
                "[id {}] (subject: {}, last verified {} against {}) {}",
                c.id,
                subj,
                c.observed_at.format("%Y-%m-%d"),
                c.verified_against,
                c.statement
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let user = format!(
        "A new fact was observed. Decide how it relates to the existing active facts below.\n\n\
         New fact: \"{}\"\nSubject: {}\n\nExisting facts:\n{}\n\n\
         Rules — evaluate in this order:\n\
         1. \"supersede\": the new fact CHANGES something an existing fact states — a value (port, path, version, host), a status, a date-bound state, or a decision — so that fact's specific claim is now WRONG or OBSOLETE. List every such id in \"supersedes\". Do NOT supersede merely because the new fact covers the same topic, is newer, or is more comprehensive while the old claim is still true. A broader overview or summary fact NEVER supersedes a more detailed fact about the same thing while those details remain true — in that case choose add, even if the subjects overlap.\n\
         2. \"add\": otherwise, if the new fact contains ANY information absent from the existing facts — another host, a later step, a path, a rollback location, a remaining problem, a different aspect — and the existing facts stay true. The SAME subject does not make it a noop: same subject + new detail = \"add\".\n\
         3. \"noop\": ONLY if the new fact adds nothing beyond exactly one existing fact (same claims, same values, same scope) — a pure re-verification. Give that fact's id as \"target\".\n\
         When uncertain between add and noop, choose add — never discard information that is still true. When a stated value clearly differs from an existing fact's value for the same thing, that is supersede, not add.\n\n\
         Return ONLY one of:\n\
         {{\"action\":\"add\"}}\n\
         {{\"action\":\"noop\",\"target\":<id>}}\n\
         {{\"action\":\"supersede\",\"supersedes\":[<id>,...]}}",
        statement,
        subject.unwrap_or("(none)"),
        listing
    );
    let answer = call_deepseek_detailed(
        st,
        "You reconcile newly observed facts against existing verified facts. Return ONLY valid JSON. No explanation.",
        &user,
    )
    .await
    .map_err(|e| match e {
        DeepSeekError::Unconfigured => ReconcileSkip::llm_unconfigured(),
        DeepSeekError::Timeout => ReconcileSkip::llm_timeout(),
        DeepSeekError::Transport(_) => ReconcileSkip::llm_transport_error(),
        DeepSeekError::HttpStatus(code) => ReconcileSkip::llm_http_error(code),
        DeepSeekError::InvalidBody(_) => ReconcileSkip::llm_invalid_json(),
    })?;
    let candidate_ids: Vec<i64> = candidates.iter().map(|c| c.id).collect();
    parse_reconcile_decision(&answer, &candidate_ids)
}

async fn insert_fact<'e, E>(ex: E, input: &ObserveInput, embedding: Option<&str>) -> Result<i64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let row: (i64,) = sqlx::query_as(
        "INSERT INTO agent_knowledge.facts
           (statement, subject, project_id, source_path, verified_against, confidence, embedding, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7::vector, $8)
         RETURNING id",
    )
    .bind(&input.statement)
    .bind(&input.subject)
    .bind(input.project_id)
    .bind(&input.source_path)
    .bind(input.verified_against.as_deref().unwrap_or("manual"))
    .bind(input.confidence)
    .bind(embedding)
    .bind(&input.created_by)
    .fetch_one(ex)
    .await?;
    Ok(row.0)
}

/// Re-verification: bump observed_at + observe_count; the newest verification
/// method/confidence win when explicitly provided. valid_from is untouched.
/// Returns false when the target vanished (invalidated concurrently).
async fn noop_update(st: &AppState, target: i64, input: &ObserveInput) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE agent_knowledge.facts
         SET observed_at = now(), observe_count = observe_count + 1,
             verified_against = COALESCE($2, verified_against),
             confidence = COALESCE($3, confidence)
         WHERE id = $1 AND invalidated_at IS NULL",
    )
    .bind(target)
    .bind(&input.verified_against)
    .bind(input.confidence)
    .execute(&st.pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

async fn supersede_insert(
    st: &AppState,
    input: &ObserveInput,
    embedding: Option<&str>,
    ids: &[i64],
) -> Result<(i64, Vec<i64>), sqlx::Error> {
    let mut tx = st.pool.begin().await?;
    let new_id = insert_fact(&mut *tx, input, embedding).await?;
    // The invalidated_at IS NULL guard makes a double-supersede harmless.
    let rows = sqlx::query(
        "UPDATE agent_knowledge.facts
         SET invalidated_at = now(), superseded_by = $1
         WHERE id = ANY($2::bigint[]) AND invalidated_at IS NULL
         RETURNING id",
    )
    .bind(new_id)
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((new_id, rows.iter().map(|r| r.get::<i64, _>("id")).collect()))
}

// ---- journal --------------------------------------------------------------

// Serializes the read-modify-write append + ingest of the journal file
// (agent_write in Node was mutex-serialized; same idea, scoped to the journal).
static JOURNAL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Best-effort journal append + ingest AFTER the DB commit. Never fails the
/// request; returns false (and logs) on any error — same philosophy as the
/// embeddings-after-commit step in ingest.rs.
async fn journal_append(
    st: &AppState,
    input: &ObserveInput,
    action: &str,
    id: i64,
    superseded: &[i64],
    reconciliation: &str,
) -> bool {
    let _guard = JOURNAL_LOCK.lock().await;
    let now = chrono::Utc::now();
    // First path segment must be a safe slug under the write root: knowledge/kurt/...
    let rel = format!("knowledge/kurt/facts-journal-{}.md", now.format("%Y-%m"));
    let root = std::path::Path::new(&st.cfg.write_root);
    let path = root.join(&rel);
    let mut content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => format!(
            "# Kurt facts journal — {}\n\nAppend-only journal of /api/agent/observe reconciliations. \
             The source of truth is the agent_knowledge.facts table; this file makes journal \
             entries searchable through Kurt.\n",
            now.format("%Y-%m")
        ),
    };
    let mut entry = format!(
        "\n## {} {} fact #{}\n\n{}\n\n- reconciliation: {}\n- by: {}\n",
        now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        action,
        id,
        input.statement,
        reconciliation,
        input.created_by
    );
    if let Some(s) = &input.subject {
        entry.push_str(&format!("- subject: {s}\n"));
    }
    if let Some(p) = &input.project_name {
        entry.push_str(&format!("- project: {p}\n"));
    }
    if let Some(v) = &input.verified_against {
        entry.push_str(&format!("- verified_against: {v}\n"));
    }
    if let Some(c) = input.confidence {
        entry.push_str(&format!("- confidence: {c}\n"));
    }
    if let Some(sp) = &input.source_path {
        entry.push_str(&format!("- source: {sp}\n"));
    }
    if !superseded.is_empty() {
        let ids: Vec<String> = superseded.iter().map(|i| format!("#{i}")).collect();
        entry.push_str(&format!("- superseded: {}\n", ids.join(", ")));
    }
    content.push_str(&entry);
    if let Err(e) = atomic_write(&path, root, &content) {
        log_err("facts journal write", &e);
        return false;
    }
    let doc = match ingest::document_for_content(&rel, &content) {
        Some(d) => d,
        None => return false,
    };
    match ingest::ingest_document(&st.pool, &doc).await {
        Ok(_) => true,
        Err(e) => {
            log_err("facts journal ingest", &e);
            false
        }
    }
}


mod audit;
mod decisions;
pub(crate) mod hygiene;
mod lifecycle;
mod reconcile;
mod routes;
pub use audit::agent_facts_audit;
pub use decisions::agent_decisions;
pub use lifecycle::{agent_fact_move, agent_fact_retract, agent_fact_verify};
pub use reconcile::agent_reconcile_pending;
pub use routes::*;
