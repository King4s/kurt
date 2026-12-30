mod write_ops;
pub(crate) use write_ops::{atomic_write, run_knowledge_ingest};
use write_ops::{agent_delete, agent_write, crawl_route, knowledge_ingest_route, knowledge_stats};

// kurt-api (Rust) — faithful port of the deployed admin-dashboard agent knowledge
// API (Kurt). Drop-in: same paths, status codes, error JSON, response shapes.
// Scope of THIS slice: the agent-facing read/query core every agent depends on
// (health, query, context, projects, sessions, live-status GET). Write-indexing,
// ingest, live-data execution, md-indexer, and the dashboard UI/ops are separate
// slices (see report). SQL preserved verbatim from Node; hardcoded values are
// config-driven (config.rs). Errors are logged (log_err) so 500s are diagnosable.
mod auth;
mod config;
mod scope;
mod chunker;
mod ingest;
mod live_guard;
mod agent2;
mod mdindex;
mod live_data;
mod knowledge;
mod embed;
mod facts;
mod autoingest;
mod query_log;
mod curator;
mod forge_hook;
mod brain;
#[allow(dead_code, clippy::all)]
mod fang_sql_guard;
#[allow(dead_code, clippy::all)]
mod fang_path_scope;

use auth::{AgentAuth, AgentContext};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use config::{canonical_project_name, Config};
use serde_json::{json, Value};
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use std::collections::HashMap;
use std::time::Duration;
use std::sync::Arc;

pub(crate) fn log_err(context: &str, e: &dyn std::fmt::Display) {
    eprintln!("[kurt-api] {context}: {e}");
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) cfg: Arc<Config>,
    pub(crate) pool: PgPool,
    pub(crate) auth: Arc<AgentAuth>,
    pub(crate) http: reqwest::Client,
    pub(crate) md: Arc<mdindex::MdConfig>,
    // Fase 4: delt overlap-guard for knowledge-ingest (manuel route venter via
    // lock().await; auto-ingest-tasken skipper sit tick ved try_lock-fejl).
    pub(crate) ingest_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) ingest_status: Arc<autoingest::IngestStatus>,
    // Authenticated Forgejo delivery IDs are reserved before a fact is
    // persisted, preventing concurrent/replayed webhooks from repeating work.
    pub(crate) forge_delivery_dedupe: Arc<forge_hook::DeliveryDeduper>,
}

pub(crate) fn err(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({ "error": msg }))).into_response()
}

fn api_key(headers: &HeaderMap) -> Option<String> {
    headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(|s| s.to_string())
}

// requireAgentKey: 401 on invalid/missing.
pub(crate) fn require_key(st: &AppState, headers: &HeaderMap) -> Result<AgentContext, Response> {
    st.auth
        .authenticate(api_key(headers).as_deref())
        .map_err(|_| err(StatusCode::UNAUTHORIZED, "Invalid or missing API key"))
}
pub(crate) fn require_admin(st: &AppState, headers: &HeaderMap) -> Result<AgentContext, Response> {
    let ctx = require_key(st, headers)?;
    if !ctx.is_admin {
        return Err(err(StatusCode::FORBIDDEN, "Administrative agent key required"));
    }
    Ok(ctx)
}

#[derive(Debug, Clone)]
pub(crate) enum DeepSeekError {
    Unconfigured,
    Timeout,
    Transport(String),
    HttpStatus(u16),
    InvalidBody(String),
}

impl DeepSeekError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Unconfigured => "AI gateway is not configured".to_string(),
            Self::Timeout => "AI gateway request timed out".to_string(),
            Self::Transport(e) => e.clone(),
            Self::HttpStatus(code) => format!("AI gateway returned HTTP {code}"),
            Self::InvalidBody(e) => format!("invalid JSON from AI gateway: {e}"),
        }
    }
}

// callDeepSeekDetailed -> ai-gateway /api/ai/internal/agent-query, returns .answer
// with typed error categories so fail-open callers can report exact skip reasons.
pub(crate) async fn call_deepseek_detailed(
    st: &AppState,
    system: &str,
    user: &str,
) -> Result<String, DeepSeekError> {
    if st.cfg.ai_gateway_url.trim().is_empty() || st.cfg.ai_gateway_service_key.trim().is_empty() {
        return Err(DeepSeekError::Unconfigured);
    }
    let url = format!("{}/api/ai/internal/agent-query", st.cfg.ai_gateway_url);
    let resp = st
        .http
        .post(&url)
        .header("Content-Type", "application/json")
        .header("x-service-key", &st.cfg.ai_gateway_service_key)
        .json(&json!({ "system": system, "user": user, "model": st.cfg.deepseek_model }))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                DeepSeekError::Timeout
            } else {
                DeepSeekError::Transport(e.to_string())
            }
        })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(DeepSeekError::HttpStatus(status.as_u16()));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| DeepSeekError::InvalidBody(e.to_string()))?;
    Ok(v.get("answer").and_then(|a| a.as_str()).unwrap_or("").to_string())
}

// callDeepSeek -> ai-gateway /api/ai/internal/agent-query, returns .answer
pub(crate) async fn call_deepseek(st: &AppState, system: &str, user: &str) -> Result<String, String> {
    call_deepseek_detailed(st, system, user)
        .await
        .map_err(|e| e.message())
}

// semanticRank — batches of 10, asks the model for a {"ranking":[...]} order.
// Best-effort: on any error the batch keeps keyword order (matches Node fallback).
async fn semantic_rank(st: &AppState, query: &str, hits: Vec<scope::SearchHit>) -> Vec<scope::SearchHit> {
    if st.cfg.disable_semantic_ranking || hits.is_empty() {
        return hits;
    }
    // KURT_RERANKER=local[-jina|-bge]: local cross-encoder on the fused top-20
    // instead of DeepSeek (DeepSeek then only composes the answer). Any failure
    // silently keeps the incoming (RRF/keyword) order.
    if embed::local_rerank_enabled() {
        return local_rerank_hits(query, hits).await;
    }
    let mut out: Vec<scope::SearchHit> = Vec::new();
    let mut idxs: Vec<scope::SearchHit> = hits;
    let batch_size = 10;
    // process in batches, preserving Node semantics closely enough for ordering
    let mut i = 0;
    while i < idxs.len() {
        let end = (i + batch_size).min(idxs.len());
        let batch: Vec<&scope::SearchHit> = idxs[i..end].iter().collect();
        let texts: Vec<String> = batch
            .iter()
            .enumerate()
            .map(|(j, c)| {
                let hp = if c.heading_path.is_empty() { "Top" } else { &c.heading_path };
                let t: String = c.chunk_text.chars().take(500).collect();
                format!("[{j}] {hp}:\n{t}")
            })
            .collect();
        let prompt = format!(
            "Rank these documentation chunks by relevance to the query. Return JSON array of indices ordered by relevance (most relevant first). Only include relevant indices.\n\nQuery: \"{}\"\n\nChunks:\n{}\n\nReturn ONLY: {{\"ranking\": [0, 2, 1, ...]}}",
            query,
            texts.join("\n\n---\n\n")
        );
        let ranked_order: Option<Vec<usize>> = call_deepseek_ranker(st, &prompt).await.ok();
        match ranked_order {
            Some(order) => {
                let mut taken = vec![false; batch.len()];
                // push in ranked order
                let base = i;
                for k in order {
                    if k < batch.len() && !taken[k] {
                        taken[k] = true;
                        out.push(clone_hit(&idxs[base + k]));
                    }
                }
                // Node only appends ranked indices; unranked chunks in the batch are dropped
                // from the ranked list. To stay safe (never lose a keyword hit), append leftovers.
                for (k, was) in taken.iter().enumerate() {
                    if !was {
                        out.push(clone_hit(&idxs[base + k]));
                    }
                }
            }
            None => {
                for h in &idxs[i..end] {
                    out.push(clone_hit(h));
                }
            }
        }
        i = end;
    }
    idxs.clear();
    out
}

/// Local cross-encoder rerank of the top-20 hits; tail keeps its order.
/// Reranked-but-unlisted and beyond-20 hits are appended (never lose a hit).
async fn local_rerank_hits(query: &str, hits: Vec<scope::SearchHit>) -> Vec<scope::SearchHit> {
    let top_n = hits.len().min(20);
    let docs: Vec<String> = hits[..top_n]
        .iter()
        .map(|c| {
            let hp = if c.heading_path.is_empty() { "Top" } else { &c.heading_path };
            let t: String = c.chunk_text.chars().take(500).collect();
            format!("{hp}:\n{t}")
        })
        .collect();
    match embed::rerank_local(query.to_string(), docs).await {
        Some(order) => {
            let mut out: Vec<scope::SearchHit> = Vec::with_capacity(hits.len());
            let mut taken = vec![false; top_n];
            for k in order {
                if k < top_n && !taken[k] {
                    taken[k] = true;
                    out.push(clone_hit(&hits[k]));
                }
            }
            for (k, was) in taken.iter().enumerate() {
                if !was {
                    out.push(clone_hit(&hits[k]));
                }
            }
            out.extend(hits.into_iter().skip(top_n));
            out
        }
        None => hits, // silent fallback: keep fused (RRF) order
    }
}

fn clone_hit(h: &scope::SearchHit) -> scope::SearchHit {
    scope::SearchHit {
        source_path: h.source_path.clone(),
        heading_path: h.heading_path.clone(),
        chunk_text: h.chunk_text.clone(),
    }
}

pub(crate) async fn call_deepseek_ranker(st: &AppState, prompt: &str) -> Result<Vec<usize>, String> {
    let url = format!("{}/api/ai/internal/agent-query", st.cfg.ai_gateway_url);
    let resp = st
        .http
        .post(&url)
        .header("x-service-key", &st.cfg.ai_gateway_service_key)
        .json(&json!({
            "system": "You rank document chunks by relevance. Return ONLY valid JSON. No explanation.",
            "user": prompt,
            "model": st.cfg.deepseek_model
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    let answer = v.get("answer").and_then(|a| a.as_str()).unwrap_or("");
    let parsed: Value = serde_json::from_str(answer)
        .or_else(|_| {
            // extract first {...}
            if let (Some(s), Some(e)) = (answer.find('{'), answer.rfind('}')) {
                serde_json::from_str(&answer[s..=e])
            } else {
                // "" is guaranteed invalid JSON (EOF), so this always yields Err —
                // unlike "null", which parses successfully and made unwrap_err panic
                serde_json::from_str::<Value>("")
            }
        })
        .map_err(|e| e.to_string())?;
    let ranking = parsed.get("ranking").and_then(|r| r.as_array()).cloned().unwrap_or_default();
    Ok(ranking.iter().filter_map(|x| x.as_u64().map(|u| u as usize)).collect())
}

// ---- handlers ----

async fn health(State(st): State<AppState>) -> Response {
    let probe = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&st.pool),
    )
    .await;
    match probe {
        Ok(Ok(_)) => (StatusCode::OK, Json(json!({ "status": "ok", "db": "ok" }))).into_response(),
        Ok(Err(e)) => {
            log_err("health db probe", &e);
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "degraded", "db": "error" }))).into_response()
        }
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "degraded", "db": "timeout" }))).into_response(),
    }
}

async fn agent_query(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let started = std::time::Instant::now();
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let question = body.get("question").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if question.is_empty() {
        return err(StatusCode::BAD_REQUEST, "question is required");
    }
    let project = body.get("project").and_then(|v| v.as_str()).unwrap_or("");
    let tags: Vec<String> = body
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let max_files = body.get("max_files").and_then(|v| v.as_u64()).unwrap_or(8) as usize;

    let canonical = canonical_project_name(&st.cfg, project);
    if !project.is_empty() && canonical.is_empty() {
        return err(StatusCode::BAD_REQUEST, "project is not recognised");
    }
    if !canonical.is_empty() && !st.auth.can_access_project(&st.cfg, &ctx, &canonical) {
        return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
    }

    // resolve scope: project -> resolve_scope; else resolve_all_scopes(allowed)
    let scope_res = if !canonical.is_empty() {
        scope::resolve_scope(&st.pool, &st.cfg, &canonical, tags.clone()).await
    } else {
        let allowed = st.auth.project_names_for(&ctx);
        scope::resolve_all_scopes(&st.pool, &st.cfg, tags.clone(), allowed).await
    };
    let scope = match scope_res {
        Ok(s) => s,
        Err(e) => {
            // KurtScopeError -> 400 with code (matches Node); DB -> 500
            let status = if e.code == "KURT_DB" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::BAD_REQUEST };
            return (status, Json(json!({ "error": e.message, "code": e.code }))).into_response();
        }
    };

    let limit = ((max_files * 3).min(24)) as i64;
    // Hybrid RRF: embed the question locally (multilingual-e5-small); None
    // (disabled/failed) keeps today's pure-FTS behavior.
    let query_embedding = embed::embed_query(&question).await;
    let hits = match scope::keyword_search(
        &st.pool,
        &question,
        &scope.tags,
        &scope.source_prefixes,
        limit,
        query_embedding.as_deref(),
    )
    .await
    {
        Ok(h) => h,
        Err(e) if query_embedding.is_some() => {
            // Hybrid failure must not fail the request: retry pure FTS,
            // which is the exact pre-embedding behavior.
            log_err("agent_query hybrid search failed, falling back to FTS", &e);
            match scope::keyword_search(&st.pool, &question, &scope.tags, &scope.source_prefixes, limit, None).await {
                Ok(h) => h,
                Err(e) => {
                    log_err("agent_query keyword_search", &e);
                    return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
                }
            }
        }
        Err(e) => {
            log_err("agent_query keyword_search", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    // Live-data augmentation (deployed live-data.js): plan + run guarded read-only
    // queries against the configured external DBs the key may see.
    let live_results: Vec<Value> = if live_data::is_enabled() {
        let sources = live_data::sources_for_request(ctx.is_admin, |p| {
            st.auth.can_access_project(&st.cfg, &ctx, p)
        });
        if sources.is_empty() {
            vec![]
        } else {
            let plan = live_data::plan_live_queries(&st, &question, &sources).await;
            if plan.is_empty() {
                vec![]
            } else {
                live_data::execute_plan(&st, &plan).await
            }
        }
    } else {
        vec![]
    };

    if hits.is_empty() && live_results.is_empty() {
        let answer = if !canonical.is_empty() {
            format!("No relevant context found in {canonical}. Try without a project to search everything this key can see.")
        } else {
            "No relevant context found in any project this key can see.".to_string()
        };
        // Fase 4: fire-and-forget query-log (top_score altid NULL for 'query').
        query_log::log_query(&st, "query", &question, project, &ctx.digest, 0, None, started.elapsed().as_millis());
        return Json(json!({
            "answer": answer,
            "sources": [],
            "files_searched": 0,
            "source_of_truth": "kurt-postgresql",
            "filesystem_fallback": false
        }))
        .into_response();
    }

    let ranked = semantic_rank(&st, &question, hits).await;

    // Fase 3: verified-facts enrichment. Reuses the RRF query embedding computed
    // above (query-prefixed — matches the facts' passage embeddings). Degrades
    // quietly: embeddings off/failed or no matching facts => no block, no
    // "facts" response field, behavior identical to before.
    let facts = match query_embedding.as_deref() {
        Some(emb) => facts::facts_for_query(&st, &ctx, emb).await,
        None => Vec::new(),
    };

    let selected: Vec<&scope::SearchHit> = ranked.iter().take(max_files).collect();
    let context_block = selected
        .iter()
        .map(|r| format!("--- {} > {} ---\n{}", r.source_path, r.heading_path, r.chunk_text))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut sources: Vec<String> = selected.iter().map(|r| format!("{}#{}", r.source_path, r.heading_path)).collect();
    for r in &live_results {
        if r.get("ok").and_then(|o| o.as_bool()).unwrap_or(false) {
            if let Some(src) = r.get("source").and_then(|s| s.as_str()) {
                sources.push(format!("live:{src}"));
            }
        }
    }
    let live_block = if live_results.is_empty() { String::new() } else { live_data::live_context_block(&live_results) };
    // Facts sit between excerpts and live results — the prompt ranks them the
    // same way (above documentation, below live query results).
    let facts_block = facts::facts_context_block(&facts);
    let full_context = [context_block, facts_block, live_block]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut system_prompt = String::from("You are Kurt, a project knowledge base assistant. Answer questions based solely on the provided context. Documentation excerpts describe history and decisions; blocks marked \"Live database result\" are fresh read-only query results and are authoritative for current state. Be concise and specific; if information is missing, state exactly what is missing.");
    if !facts.is_empty() {
        system_prompt.push_str(facts::FACTS_SYSTEM_PROMPT);
    }
    let user_msg = format!("Context:\n\n{full_context}\n\n---\n\nQuestion: {question}");
    let answer = match call_deepseek(&st, &system_prompt, &user_msg).await {
        Ok(a) => a,
        Err(e) => {
            log_err("agent_query call_deepseek", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, &e);
        }
    };
    let mut resp = json!({
        "answer": answer,
        "sources": sources,
        "files_searched": selected.len(),
        "live_data": live_data::response_live_data(&live_results),
        "source_of_truth": "kurt-postgresql",
        "filesystem_fallback": false
    });
    if !facts.is_empty() {
        resp["facts"] = facts::facts_response_json(&facts);
    }
    // Fase 4: fire-and-forget query-log (top_score altid NULL for 'query' —
    // agent_query har intet sammenligneligt scoretal; svaret er LLM-komponeret).
    query_log::log_query(&st, "query", &question, project, &ctx.digest, selected.len() as i64, None, started.elapsed().as_millis());
    Json(resp).into_response()
}

async fn agent_context(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let project = canonical_project_name(&st.cfg, q.get("project").map(|s| s.as_str()).unwrap_or(""));
    if project.is_empty() {
        return err(StatusCode::BAD_REQUEST, "project is required");
    }
    if !st.auth.can_access_project(&st.cfg, &ctx, &project) {
        return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
    }
    let tags: Vec<String> = q
        .get("tags")
        .map(|s| s.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect())
        .unwrap_or_default();
    let scope = match scope::resolve_scope(&st.pool, &st.cfg, &project, tags).await {
        Ok(s) => s,
        Err(e) => {
            let status = if e.code == "KURT_DB" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::BAD_REQUEST };
            return (status, Json(json!({ "error": e.message, "code": e.code }))).into_response();
        }
    };
    let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).filter(|v: &i64| *v >= 1).map(|v| v.min(24)).unwrap_or(8);
    // getKurtContext SQL (verbatim)
    let rows = sqlx::query(
        r#"SELECT d.id, d.source_path, d.title, d.category, d.language, d.tags, d.updated_at,
      string_agg(c.chunk_text, E'\n\n' ORDER BY c.chunk_index) AS content,
      CASE WHEN lower(d.source_path) ~ '(^|/)(releases?|backups?|artifacts?|archives?)(/|$)' THEN 1 ELSE 0 END AS archive_rank
    FROM agent_knowledge.documents d
    JOIN agent_knowledge.chunks c ON c.doc_id = d.id
    WHERE EXISTS (SELECT 1 FROM unnest($1::text[]) AS scope_prefix
        WHERE lower(d.source_path) = scope_prefix
           OR left(lower(d.source_path), char_length(scope_prefix) + 1) = scope_prefix || '/')
      AND (cardinality($2::text[]) = 0 OR d.tags ?| $2::text[])
      AND lower(d.source_path) !~ '(^|/)(releases?|backups?|artifacts?|archives?)(/|$)'
    GROUP BY d.id, d.source_path, d.title, d.category, d.language, d.tags, d.updated_at
    ORDER BY archive_rank, d.updated_at DESC, d.source_path
    LIMIT $3"#,
    )
    .bind(&scope.source_prefixes)
    .bind(&scope.tags)
    .bind(limit)
    .fetch_all(&st.pool)
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            log_err("agent_context query", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };
    let budget: usize = 24000;
    let per_doc: usize = 8000;
    let mut files = Vec::new();
    let mut blocks = Vec::new();
    let mut total = 0usize;
    for row in rows {
        if total >= budget {
            break;
        }
        let remaining = budget - total;
        let content_full: String = row.get::<Option<String>, _>("content").unwrap_or_default();
        let take = remaining.min(per_doc);
        let content: String = content_full.chars().take(take).collect();
        if content.is_empty() {
            continue;
        }
        let source_path: String = row.get("source_path");
        let id: i64 = row.get("id");
        let updated_at: chrono::DateTime<chrono::Utc> = row.get("updated_at");
        files.push(json!({
            "path": source_path, "chars": content.chars().count(),
            "document_id": id.to_string(),  // node-pg int8-as-string
            "updated_at": updated_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        }));
        blocks.push(format!("--- {source_path} ---\n{content}"));
        total += content.chars().count();
    }
    Json(json!({
        "source_of_truth": "kurt-postgresql",
        "filesystem_fallback": false,
        "project": scope.project,
        "files": files,
        "context": blocks.join("\n\n"),
        "total_chars": total
    }))
    .into_response()
}

async fn agent_projects_get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    // read authenticator: agent key required (dashboard cookie path not ported in this slice)
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let allowed = st.auth.project_names_for(&ctx);
    if let Some(list) = &allowed {
        if list.is_empty() {
            return err(StatusCode::FORBIDDEN, "API key has no project scopes");
        }
    }
    let rows = sqlx::query(
        r#"SELECT p.*, COUNT(s.id) as session_count, MAX(s.started_at) as last_active,
          COUNT(s.id) FILTER (WHERE s.status='active') as active_sessions
        FROM agent_projects p LEFT JOIN agent_sessions s ON s.project_id = p.id
        WHERE ($1::text[] IS NULL OR p.name = ANY($1::text[]))
        GROUP BY p.id ORDER BY last_active DESC NULLS LAST"#,
    )
    .bind(allowed.as_ref())
    .fetch_all(&st.pool)
    .await;
    match rows {
        Ok(r) => Json(json!({ "projects": rows_to_json(&r) })).into_response(),
        Err(e) => {
            log_err("agent_projects_get", &e);
            err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())
        }
    }
}

// Generic row->json (node-pg compatible enough for read endpoints).
pub(crate) fn rows_to_json(rows: &[sqlx::postgres::PgRow]) -> Vec<Value> {
    rows.iter().map(pg_row_to_json).collect()
}
pub(crate) fn pg_row_to_json(row: &sqlx::postgres::PgRow) -> Value {
    use sqlx::Column;
    use sqlx::TypeInfo;
    let mut map = serde_json::Map::new();
    for col in row.columns() {
        let name = col.name();
        let ty = col.type_info().name();
        let v: Value = match ty {
            "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" => row.try_get::<Option<String>, _>(name).ok().flatten().map(Value::from).unwrap_or(Value::Null),
            "INT8" | "BIGINT" => row.try_get::<Option<i64>, _>(name).ok().flatten().map(Value::from).unwrap_or(Value::Null),
            "INT4" => row.try_get::<Option<i32>, _>(name).ok().flatten().map(Value::from).unwrap_or(Value::Null),
            "BOOL" => row.try_get::<Option<bool>, _>(name).ok().flatten().map(Value::from).unwrap_or(Value::Null),
            "UUID" => row.try_get::<Option<uuid::Uuid>, _>(name).ok().flatten().map(|u| Value::from(u.to_string())).unwrap_or(Value::Null),
            "TIMESTAMPTZ" | "TIMESTAMP" => row
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>(name)
                .ok()
                .flatten()
                .map(|d| Value::from(d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)))
                .unwrap_or(Value::Null),
            "JSON" | "JSONB" => row.try_get::<Option<Value>, _>(name).ok().flatten().unwrap_or(Value::Null),
            "TEXT[]" | "_TEXT" | "VARCHAR[]" | "_VARCHAR" => row
                .try_get::<Option<Vec<String>>, _>(name)
                .ok()
                .flatten()
                .map(Value::from)
                .unwrap_or(Value::Null),
            _ => row.try_get::<Option<String>, _>(name).ok().flatten().map(Value::from).unwrap_or(Value::Null),
        };
        map.insert(name.to_string(), v);
    }
    Value::Object(map)
}


#[tokio::main]
async fn main() {
    let cfg = Config::from_env();
    let auth = match AgentAuth::new(&cfg) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[kurt-api] config error: {e}");
            std::process::exit(1);
        }
    };
    let port = cfg.port;
    let pool = PgPoolOptions::new()
        .max_connections(std::env::var("DB_POOL_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(10))
        .connect(&cfg.database_url)
        .await
        .expect("cannot connect to Postgres");

    let auto_ingest_mins = cfg.auto_ingest_mins;
    let forge_delivery_ttl = Duration::from_secs(cfg.forge_webhook_delivery_ttl_secs);
    let forge_delivery_capacity = cfg.forge_webhook_delivery_capacity;
    let st = AppState {
        cfg: Arc::new(cfg),
        pool,
        auth: Arc::new(auth),
        http: reqwest::Client::new(),
        md: Arc::new(mdindex::MdConfig::from_env()),
        ingest_lock: Arc::new(tokio::sync::Mutex::new(())),
        ingest_status: Arc::new(autoingest::IngestStatus::new(auto_ingest_mins)),
        forge_delivery_dedupe: Arc::new(forge_hook::DeliveryDeduper::new(
            forge_delivery_ttl,
            forge_delivery_capacity,
        )),
    };

    // Warm the local embedding model off the request path (~6s load; first-ever
    // start with an empty cache dir downloads the model once). No-op when
    // KURT_DISABLE_EMBEDDINGS=1; a failed load degrades search to FTS-only.
    embed::init_background();

    // Fase 4: periodisk changed_only-ingest i baggrunden (KURT_AUTO_INGEST_MINS,
    // default 15, 0 = fra). Overlap-guard delt med den manuelle ingest-route.
    autoingest::spawn_auto_ingest(st.clone());

    let mut app = Router::new()
        .route("/api/agent/health", get(health))
        .route("/api/agent/query", post(agent_query))
        .route("/api/agent/context", get(agent_context))
        .route("/api/agent/projects", get(agent_projects_get))
        .route("/api/agent/write", post(agent_write))
        .route("/api/agent/delete", post(agent_delete))
        .route("/api/agent/observe", post(facts::agent_observe))
        // Forgejo-webhook: HMAC-auth (ingen x-api-key — Forgejo kan ikke sende
        // den; se forge_hook.rs). Body-cap 1MB håndhæves allerede ved extract.
        .route(
            "/api/agent/forge-hook",
            post(forge_hook::forge_hook)
                .layer(axum::extract::DefaultBodyLimit::max(forge_hook::MAX_BODY_BYTES)),
        )
        .route("/api/agent/facts", post(facts::agent_facts))
        .route("/api/agent/decisions", post(facts::agent_decisions))
        // Kurt Brain: shared, access-scoped project memory (migrations 0006/0007).
        .route("/api/agent/brain/recall", post(brain::recall))
        .route("/api/agent/brain/capture", post(brain::capture))
        .route("/api/agent/brain/receipt", post(brain::receipt))
        .route("/api/agent/knowledge/stats", get(knowledge_stats))
        .route("/api/agent/knowledge/search", post(knowledge::knowledge_search))
        .route("/api/agent/knowledge/view", get(knowledge::knowledge_view))
        .route("/api/agent/projects", post(agent2::projects_post))
        .route("/api/agent/live-status", get(agent2::live_status_get).post(agent2::live_status_post))
        .route("/api/agent/sessions/start", post(agent2::sessions_start))
        .route("/api/agent/sessions/end", post(agent2::sessions_end))
        .route("/api/agent/sessions", get(agent2::sessions_get))
        // crawl + knowledge routes
        .route("/api/agent/crawl", post(crawl_route))
        .route("/api/agent/knowledge/ingest", post(knowledge_ingest_route))
        .route("/api/agent/knowledge/embed-backfill", post(embed::embed_backfill))
        .route("/api/agent/curate", post(curator::agent_curate));

    // MD-index routes are gated (KURT_MD_INDEX_ROUTES, default on) so the feature can be
    // paused without a rebuild while we watch for fallout. Delete this block and the
    // mdindex route handlers once the removal is proven safe.
    if mdindex::routes_enabled() {
        app = app
            .route("/md-index/api/list", get(mdindex::list))
            .route("/md-index/api/export", get(mdindex::export))
            .route("/md-index/api/view", get(mdindex::view))
            .route("/md-index/api/headings", get(mdindex::headings))
            .route("/md-index/api/create", post(mdindex::create))
            .route("/md-index/api/update", post(mdindex::update))
            .route("/md-index/api/delete", post(mdindex::delete));
    }

    let app = app.with_state(st);

    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    eprintln!("[kurt-api] listening on {addr}");
    axum::serve(listener, app).await.expect("serve");
}
