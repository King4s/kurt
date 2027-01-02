use super::*;

// ---- POST /api/agent/observe ----------------------------------------------

pub async fn agent_observe(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_admin(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let input = match parse_observe_input(&st, &body, &ctx.digest).await {
        Ok(i) => i,
        Err(r) => return r,
    };
    match observe_fact(&st, &input).await {
        Ok(v) => Json(v).into_response(),
        // Cause already logged at the failing site inside observe_fact; keep the
        // exact external contract of the original handler (500 "database error").
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "database error"),
    }
}

/// Core observe flow (steps 2-7 of the module contract), shared by
/// POST /api/agent/observe and the Forgejo webhook (forge_hook.rs), which calls
/// it directly in-process instead of over HTTP. Every failure site logs its own
/// context via log_err; the returned Err is a short cause string for the caller.
pub(crate) async fn observe_fact(st: &AppState, input: &ObserveInput) -> Result<Value, String> {
    // (2) exact-match fast path — re-verification is cheap: no embedding, no LLM.
    let exact: Option<i64> = match sqlx::query_scalar(
        "SELECT id FROM agent_knowledge.facts
         WHERE invalidated_at IS NULL
           AND lower(btrim(statement)) = lower(btrim($1))
           AND subject IS NOT DISTINCT FROM $2
         LIMIT 1",
    )
    .bind(&input.statement)
    .bind(&input.subject)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            log_err("observe exact-match", &e);
            return Err("exact-match lookup failed".into());
        }
    };
    if let Some(target) = exact {
        match noop_update(st, target, input).await {
            Ok(true) => {
                let journal = journal_append(st, input, "noop", target, &[], "exact").await;
                return Ok(observe_response_json("noop", target, &[], "exact", None, journal));
            }
            Ok(false) => {} // invalidated concurrently — fall through to full flow
            Err(e) => {
                log_err("observe noop update", &e);
                return Err("noop update failed".into());
            }
        }
    }

    // (3) embeddings: passage for storage, query for candidate lookup (e5 is
    // asymmetric — stored facts are passages, lookups use the query prefix).
    let passage_emb = embed::embed_passages(vec![input.statement.clone()])
        .await
        .and_then(|mut v| v.pop());
    let query_emb = embed::embed_query(&input.statement).await;
    let passage_lit = passage_emb.as_deref().map(embed::vector_literal);

    // Embeddings unavailable => skip candidates + LLM, INSERT with what we have
    // (embedding NULL when passage embedding failed too; backfill catches up).
    let (decision, reconciliation, skip): (Decision, &str, Option<ReconcileSkip>) =
        if query_emb.is_none() && input.subject.is_none() {
            (Decision::Add, "none", Some(ReconcileSkip::no_embedding_or_subject()))
        } else {
            // (4) candidates: subject leg + cosine leg, dedup, cap 12.
            let mut lookup_failed = false;
            let candidates = match find_candidates(st, input.subject.as_deref(), query_emb.as_deref()).await {
                Ok(c) => c,
                Err(e) => {
                    log_err("observe candidates", &e);
                    lookup_failed = true;
                    Vec::new() // degraded lookup must not lose the fact
                }
            };
            if lookup_failed {
                (Decision::Add, "failed-open", Some(ReconcileSkip::candidate_lookup_error()))
            } else if candidates.is_empty() {
                (Decision::Add, "none", Some(ReconcileSkip::no_candidates()))
            } else {
                // (5) one LLM call; fail-open to add on any error/invalid answer.
                match reconcile_llm(st, &input.statement, input.subject.as_deref(), &candidates).await {
                    Ok(d) => (d, "llm", None),
                    Err(reason) => (Decision::Add, "failed-open", Some(reason)),
                }
            }
        };

    // (6) execute.
    let (action, id, superseded, reconciliation, skip) = match decision {
        Decision::Add => {
            match insert_fact(&st.pool, input, passage_lit.as_deref()).await {
                Ok(id) => ("add", id, Vec::new(), reconciliation, skip),
                Err(e) => {
                    log_err("observe insert", &e);
                    return Err("insert failed".into());
                }
            }
        }
        Decision::Noop { target } => match noop_update(st, target, input).await {
            Ok(true) => ("noop", target, Vec::new(), reconciliation, skip),
            Ok(false) => {
                // target invalidated between candidate lookup and update: the
                // observation must still land — fail-open add.
                match insert_fact(&st.pool, input, passage_lit.as_deref()).await {
                    Ok(id) => (
                        "add",
                        id,
                        Vec::new(),
                        "failed-open",
                        Some(ReconcileSkip::concurrent_invalidation()),
                    ),
                    Err(e) => {
                        log_err("observe noop-fallback insert", &e);
                        return Err("noop-fallback insert failed".into());
                    }
                }
            }
            Err(e) => {
                log_err("observe noop update", &e);
                return Err("noop update failed".into());
            }
        },
        Decision::Supersede { ids } => {
            match supersede_insert(st, input, passage_lit.as_deref(), &ids).await {
                Ok((id, superseded)) => ("supersede", id, superseded, reconciliation, skip),
                Err(e) => {
                    log_err("observe supersede", &e);
                    return Err("supersede failed".into());
                }
            }
        }
    };

    // (7) enqueue retryable failed-open observations for later reconciliation.
    if reconciliation == "failed-open" && skip.as_ref().is_some_and(|s| s.retryable) {
        st.enqueue_pending_reconcile(id);
    }

    // (8) journal — best-effort AFTER commit.
    let journal = journal_append(st, input, action, id, &superseded, reconciliation).await;
    // (9) non-blocking hygiene warnings (never fail persistence).
    let mut warnings: Vec<String> = Vec::new();
    if let Some(subj) = input.subject.as_deref() {
        if let Ok(known_projects) = sqlx::query_scalar::<_, String>("SELECT name FROM agent_projects")
            .fetch_all(&st.pool)
            .await
        {
            if let Some((suggested, reason)) = hygiene::detect_scope_mismatch(
                subj,
                input.project_name.as_deref(),
                &known_projects,
                &st.cfg.scope_prefix_rules,
            ) {
                warnings.push(format!(
                    "scope_mismatch: suggested project '{suggested}' ({reason})"
                ));
            }
        }
        if hygiene::has_versioned_subject(subj) {
            warnings.push(format!(
                "versioned_subject: '{subj}' contains a version/date suffix; prefer a stable subject slug so future observations supersede it automatically"
            ));
        }
    }
    Ok(observe_response_json_with_warnings(
        action,
        id,
        &superseded,
        reconciliation,
        skip.as_ref(),
        journal,
        &warnings,
    ))
}

// ---- query enrichment (agent_query) ----------------------------------------

/// Cosine-distance cutoff for the VERIFIED FACTS block in /api/agent/query —
/// deliberately looser than the reconciliation cutoff (recall over precision;
/// the answer LLM weighs relevance itself).
const QUERY_FACTS_MAX_DISTANCE: f64 = 0.45;
const QUERY_FACTS_LIMIT: i64 = 5;

pub struct QueryFact {
    pub id: i64,
    pub statement: String,
    pub subject: Option<String>,
    pub observed_at: chrono::DateTime<chrono::Utc>,
    pub verified_against: String,
    pub stale: bool,
}

/// Top relevant active facts for the answer LLM, reusing the query embedding
/// already computed for RRF (query prefix — matches the facts' passage
/// embeddings, same asymmetric-e5 contract as chunks). Key visibility follows
/// /api/agent/facts: admin sees all; non-admin keys only facts whose project_id
/// is in their allowlist (project_id NULL = admin-only). Fail-quiet: any DB
/// error logs and returns an empty list — never a 500, never a changed answer
/// path.
pub async fn facts_for_query(st: &AppState, ctx: &AgentContext, query_emb: &[f32]) -> Vec<QueryFact> {
    let allowed = st.auth.project_names_for(ctx);
    if let Some(list) = &allowed {
        if list.is_empty() {
            return Vec::new();
        }
    }
    let sql = format!(
        "SELECT f.id, f.statement, f.subject, f.observed_at, f.verified_against,
                (f.observed_at < now() - interval '{STALE_INTERVAL}') AS stale
         FROM agent_knowledge.facts f
         WHERE f.invalidated_at IS NULL AND f.embedding IS NOT NULL
           AND (f.embedding <=> $1::vector) < $2
           AND ($3::text[] IS NULL
                OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($3::text[])))
         ORDER BY f.embedding <=> $1::vector
         LIMIT {QUERY_FACTS_LIMIT}"
    );
    let run = async {
        // Same query-side HNSW GUCs as the candidate lookup / facts endpoint.
        let mut tx = st.pool.begin().await?;
        sqlx::query("SET LOCAL hnsw.ef_search = 100").execute(&mut *tx).await?;
        sqlx::query("SET LOCAL hnsw.iterative_scan = 'relaxed_order'").execute(&mut *tx).await?;
        let rows = sqlx::query(&sql)
            .bind(embed::vector_literal(query_emb))
            .bind(QUERY_FACTS_MAX_DISTANCE)
            .bind(allowed.as_ref())
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(rows)
    };
    match run.await {
        Ok(rows) => rows
            .iter()
            .map(|r| QueryFact {
                id: r.get("id"),
                statement: r.get("statement"),
                subject: r.get("subject"),
                observed_at: r.get("observed_at"),
                verified_against: r.get("verified_against"),
                stale: r.get("stale"),
            })
            .collect(),
        Err(e) => {
            log_err("agent_query facts enrichment", &e);
            Vec::new()
        }
    }
}

/// Context block for the answer LLM. Empty input => empty string (no block).
pub fn facts_context_block(facts: &[QueryFact]) -> String {
    if facts.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "VERIFIED FACTS (machine-reconciled; each shows when last verified and against what):",
    );
    let now = chrono::Utc::now();
    for f in facts {
        let days = (now - f.observed_at).num_days();
        let age = if days <= 0 { "today".to_string() } else { format!("{days}d ago") };
        let marker = if f.stale {
            " — POSSIBLY STALE: not re-verified for >30 days"
        } else {
            ""
        };
        out.push_str(&format!("\n- [{age}, {}{marker}] {}", f.verified_against, f.statement));
    }
    out
}

/// One-sentence system-prompt extension, appended only when a facts block is
/// present in the context.
pub const FACTS_SYSTEM_PROMPT: &str = " Lines under VERIFIED FACTS are machine-reconciled facts with a last-verified timestamp; they override documentation excerpts but are subordinate to Live database result blocks. If you rely on a fact marked POSSIBLY STALE, say so.";

/// `facts` field for the /api/agent/query response JSON.
pub fn facts_response_json(facts: &[QueryFact]) -> Value {
    Value::Array(
        facts
            .iter()
            .map(|f| {
                json!({
                    "id": f.id,
                    "statement": f.statement,
                    "subject": f.subject,
                    "observed_at": f.observed_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    "verified_against": f.verified_against,
                    "stale": f.stale,
                })
            })
            .collect(),
    )
}

// ---- POST /api/agent/facts ------------------------------------------------

fn facts_order_clause(has_query: bool, has_emb: bool, stale_only: bool) -> &'static str {
    if has_query {
        if has_emb {
            "semantic"
        } else {
            "f.observed_at DESC"
        }
    } else if stale_only {
        "f.observed_at ASC"
    } else {
        "f.observed_at DESC"
    }
}

pub async fn agent_facts(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let query = body
        .get("query")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let subject = body
        .get("subject")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let include_invalidated = body.get("include_invalidated").and_then(|v| v.as_bool()).unwrap_or(false);
    let stale_only = body.get("stale_only").and_then(|v| v.as_bool()).unwrap_or(false);
    let limit = body
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);

    // Optional project filter (canonical name -> uuid), with key allowlist check.
    let project_id: Option<uuid::Uuid> = match body.get("project").and_then(|v| v.as_str()) {
        Some(p) if !p.trim().is_empty() => {
            let canonical = canonical_project_name(&st.cfg, p);
            if !st.auth.can_access_project(&st.cfg, &ctx, &canonical) {
                return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
            }
            let row = sqlx::query(
                "SELECT id FROM agent_projects WHERE name = $1 OR lower(name) = lower($1)
                 ORDER BY (name = $1) DESC LIMIT 1",
            )
            .bind(&canonical)
            .fetch_optional(&st.pool)
            .await;
            match row {
                Ok(Some(r)) => Some(r.get::<uuid::Uuid, _>("id")),
                Ok(None) => return bad("project is not registered"),
                Err(e) => {
                    log_err("facts project lookup", &e);
                    return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
                }
            }
        }
        _ => None,
    };

    // Query embedding (semantic ordering); unavailable -> ILIKE fallback.
    let query_emb = match &query {
        Some(q) => embed::embed_query(q).await,
        None => None,
    };

    enum Bind {
        Text(String),
        TextArr(Vec<String>),
        Uuid(uuid::Uuid),
    }
    let mut conds: Vec<String> = Vec::new();
    let mut binds: Vec<Bind> = Vec::new();
    let mut idx = 0usize;
    let ph = |binds: &mut Vec<Bind>, idx: &mut usize, b: Bind| -> String {
        binds.push(b);
        *idx += 1;
        format!("${idx}")
    };

    if !include_invalidated || stale_only {
        conds.push("f.invalidated_at IS NULL".into());
    }
    if stale_only {
        conds.push(format!("f.observed_at < now() - interval '{STALE_INTERVAL}'"));
    }
    // Non-admin scoping: only facts whose project_id belongs to the key's
    // allowlist. project_id NULL (global infra) is admin-only (conservative).
    if !ctx.is_admin {
        let allowed = st.auth.project_names_for(&ctx).unwrap_or_default();
        if allowed.is_empty() {
            return err(StatusCode::FORBIDDEN, "API key has no project scopes");
        }
        let p = ph(&mut binds, &mut idx, Bind::TextArr(allowed));
        conds.push(format!(
            "f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY({p}::text[]))"
        ));
    }
    if let Some(pid) = project_id {
        let p = ph(&mut binds, &mut idx, Bind::Uuid(pid));
        conds.push(format!("f.project_id = {p}::uuid"));
    }
    if let Some(s) = &subject {
        // exact OR prefix match: subject=$s OR subject LIKE $s||'/%'
        let p = ph(&mut binds, &mut idx, Bind::Text(s.clone()));
        conds.push(format!("(f.subject = {p} OR f.subject LIKE {p} || '/%')"));
    }
    let order: String = match (&query, &query_emb) {
        (Some(_), Some(emb)) => {
            let p = ph(&mut binds, &mut idx, Bind::Text(embed::vector_literal(emb)));
            format!("f.embedding <=> {p}::vector NULLS LAST, f.observed_at DESC")
        }
        (Some(q), None) => {
            let p = ph(&mut binds, &mut idx, Bind::Text(q.clone()));
            conds.push(format!("f.statement ILIKE '%' || {p} || '%'"));
            facts_order_clause(true, false, stale_only).to_string()
        }
        _ => facts_order_clause(false, false, stale_only).to_string(),
    };

    let where_clause = if conds.is_empty() { "TRUE".to_string() } else { conds.join("\n  AND ") };
    let sql = format!(
        "SELECT f.id, f.statement, f.subject, p.name AS project, f.source_path,
                f.observed_at, f.valid_from, f.invalidated_at, f.superseded_by,
                f.verified_against, f.confidence, f.observe_count, f.created_by,
                (f.invalidated_at IS NULL AND f.observed_at < now() - interval '{STALE_INTERVAL}') AS stale
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         WHERE {where_clause}
         ORDER BY {order}
         LIMIT {limit}"
    );
    let mut q = sqlx::query(&sql);
    for b in &binds {
        q = match b {
            Bind::Text(s) => q.bind(s),
            Bind::TextArr(a) => q.bind(a),
            Bind::Uuid(u) => q.bind(u),
        };
    }
    let rows = if query_emb.is_some() {
        // Same HNSW query-side GUCs as the candidate lookup.
        let run = async {
            let mut tx = st.pool.begin().await?;
            sqlx::query("SET LOCAL hnsw.ef_search = 100").execute(&mut *tx).await?;
            sqlx::query("SET LOCAL hnsw.iterative_scan = 'relaxed_order'").execute(&mut *tx).await?;
            let rows = q.fetch_all(&mut *tx).await?;
            tx.commit().await?;
            Ok::<_, sqlx::Error>(rows)
        };
        run.await
    } else {
        q.fetch_all(&st.pool).await
    };
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            log_err("facts query", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let ts = |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let facts: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<i64, _>("id"),
                "statement": r.get::<String, _>("statement"),
                "subject": r.get::<Option<String>, _>("subject"),
                "project": r.get::<Option<String>, _>("project"),
                "source_path": r.get::<Option<String>, _>("source_path"),
                "observed_at": ts(r.get("observed_at")),
                "valid_from": ts(r.get("valid_from")),
                "invalidated_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("invalidated_at").map(ts),
                "superseded_by": r.get::<Option<i64>, _>("superseded_by"),
                "verified_against": r.get::<String, _>("verified_against"),
                "confidence": r.get::<Option<f32>, _>("confidence"),
                "observe_count": r.get::<i32, _>("observe_count"),
                "created_by": r.get::<String, _>("created_by"),
                "stale": r.get::<bool, _>("stale"),
            })
        })
        .collect();
    Json(json!({ "facts": facts, "count": facts.len() })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_against_contract() {
        for ok in ["manual", "file", "container:app_api", "db:app_users", "api:x"] {
            assert!(valid_verified_against(ok), "{ok}");
        }
        for bad in ["", "container:", "shell", "FILE", "file :x"] {
            assert!(!valid_verified_against(bad), "{bad}");
        }
    }

    #[test]
    fn parse_reconcile_decision_classifies_valid_and_invalid_outputs() {
        assert_eq!(
            parse_reconcile_decision(r#"{"action":"add"}"#, &[1, 2]),
            Ok(Decision::Add)
        );
        assert_eq!(
            parse_reconcile_decision(r#"prefix {"action":"noop","target":2} suffix"#, &[1, 2]),
            Ok(Decision::Noop { target: 2 })
        );
        assert_eq!(
            parse_reconcile_decision(r#"{"action":"supersede","supersedes":[2,1,2]}"#, &[1, 2]),
            Ok(Decision::Supersede { ids: vec![2, 1] })
        );
        assert_eq!(
            parse_reconcile_decision("not json", &[1, 2]),
            Err(ReconcileSkip::llm_invalid_json())
        );
        assert_eq!(
            parse_reconcile_decision(r#"{"action":"noop","target":99}"#, &[1, 2]),
            Err(ReconcileSkip::llm_invalid_decision())
        );
        assert_eq!(
            parse_reconcile_decision(r#"{"action":"supersede","supersedes":[]}"#, &[1, 2]),
            Err(ReconcileSkip::llm_invalid_decision())
        );
        assert_eq!(
            parse_reconcile_decision(r#"{"action":"unknown"}"#, &[1, 2]),
            Err(ReconcileSkip::llm_invalid_decision())
        );
    }

    #[test]
    fn observe_response_includes_persistence_and_retryability_fields() {
        let exact = observe_response_json("noop", 7, &[], "exact", None, true);
        assert_eq!(exact["persisted"], true);
        assert_eq!(exact["reconciliation_skip_reason"], Value::Null);
        assert_eq!(exact["reconciliation_retryable"], false);

        let no_cfg = observe_response_json(
            "add",
            8,
            &[],
            "failed-open",
            Some(&ReconcileSkip::llm_unconfigured()),
            true,
        );
        assert_eq!(no_cfg["persisted"], true);
        assert_eq!(no_cfg["reconciliation_skip_reason"], "llm_unconfigured");
        assert_eq!(no_cfg["reconciliation_retryable"], false);

        let timeout = observe_response_json(
            "add",
            9,
            &[],
            "failed-open",
            Some(&ReconcileSkip::llm_timeout()),
            false,
        );
        assert_eq!(timeout["persisted"], true);
        assert_eq!(timeout["reconciliation_skip_reason"], "llm_timeout");
        assert_eq!(timeout["reconciliation_retryable"], true);
        assert_eq!(timeout["journal"], false);

        let http_503 = ReconcileSkip::llm_http_error(503);
        assert!(http_503.retryable);
        let http_400 = ReconcileSkip::llm_http_error(400);
        assert!(!http_400.retryable);
    }

    #[test]
    fn facts_order_prefers_oldest_when_stale_only_without_query() {
        assert_eq!(facts_order_clause(false, false, true), "f.observed_at ASC");
        assert_eq!(facts_order_clause(false, false, false), "f.observed_at DESC");
        assert_eq!(facts_order_clause(true, false, true), "f.observed_at DESC");
        assert_eq!(facts_order_clause(true, true, true), "semantic");
    }
}
