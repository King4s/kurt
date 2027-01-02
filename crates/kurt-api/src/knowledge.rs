// Kurt knowledge read routes: POST /api/agent/knowledge/search + GET /api/agent/knowledge/view
// Faithful port of deployed api/knowledge/routes.js + api/knowledge/search.js
// (hybridSearchForProject / getDocumentForProject).

use crate::{
    call_deepseek_ranker, embed, err, require_key, scope, AppState,
};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use crate::config::canonical_project_name;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::collections::HashMap;

// A full keyword-search candidate row (all fields the response shape needs).
struct Cand {
    id: i64,
    doc_id: i64,
    chunk_text: String,
    heading_path: String,
    keyword_score: f64,
    /// Ordering score of the candidate query: RRF-fused score in hybrid mode,
    /// keyword_score in pure-FTS mode (identical ordering to before).
    rank_score: f64,
    source_path: String,
    title: Option<String>,
    category: Option<String>,
    language: Option<String>,
    tags: Vec<String>,
}

fn doc_json(c: &Cand) -> Value {
    json!({
        "source_path": c.source_path,
        "title": c.title,
        "category": c.category,
        "language": c.language,
        "tags": c.tags,
    })
}

// Keyword FTS returning the full field set (hybridSearch keywordSql, verbatim
// column list + param ordering: $1 query, [tags], prefixes, [category],
// [language], [query embedding]). With a query embedding present the FTS leg
// is RRF-fused with a cosine leg (see scope::keyword_search); the shared
// filters (scope-prefix EXISTS, release/backup regex, tags/category/language)
// apply to BOTH CTE legs. With None the query is the pure-FTS one, unchanged.
const DEFAULT_SEARCH_LIMIT: u64 = 20;
const MIN_SEARCH_LIMIT: usize = 1;
const MAX_SEARCH_LIMIT: usize = 50;
const MAX_SEARCH_OFFSET: usize = 200;
const MIN_SQL_CANDIDATES: usize = 50;
const MAX_SQL_CANDIDATES: usize = 250;

fn clamp_search_window(limit: Option<u64>, offset: Option<u64>) -> (usize, usize, i64) {
    let lim = limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(MIN_SEARCH_LIMIT as u64, MAX_SEARCH_LIMIT as u64) as usize;
    let off = offset.unwrap_or(0).min(MAX_SEARCH_OFFSET as u64) as usize;
    let sql_limit = (off + lim).clamp(MIN_SQL_CANDIDATES, MAX_SQL_CANDIDATES) as i64;
    (lim, off, sql_limit)
}

#[allow(clippy::too_many_arguments)]
async fn full_keyword_search(
    pool: &PgPool,
    query: &str,
    tags: &[String],
    source_prefixes: &[String],
    category: &str,
    language: &str,
    query_embedding: Option<&[f32]>,
    sql_limit: i64,
) -> Result<Vec<Cand>, sqlx::Error> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    let or_query = scope::OR_QUERY;
    let mut doc_filters: Vec<String> = vec![
        "lower(d.source_path) !~ '(^|/)(releases?|backups?|artifacts?|archives?)(/|$)'".to_string(),
    ];
    let mut idx = 1; // $1 = query
    let has_tags = !tags.is_empty();
    if has_tags {
        idx += 1;
        doc_filters.push(format!("d.tags ?| ${idx}::text[]"));
    }
    idx += 1;
    let prefix_param = idx;
    idx += 1;
    let like_param = idx;
    doc_filters.push(format!(
        "(lower(d.source_path) = ANY(${prefix_param}::text[]) OR lower(d.source_path) LIKE ANY(${like_param}::text[]))"
    ));
    let has_cat = !category.is_empty();
    if has_cat {
        idx += 1;
        doc_filters.push(format!("d.category = ${idx}"));
    }
    let has_lang = !language.is_empty();
    if has_lang {
        idx += 1;
        doc_filters.push(format!("d.language = ${idx}"));
    }
    let scoped_cte = format!(
        "scoped_docs AS MATERIALIZED (\n  SELECT d.id, d.source_path, d.title, d.category, d.language, d.tags\n  FROM agent_knowledge.documents d\n  WHERE {}\n)",
        doc_filters.join("\n    AND ")
    );
    let keyword_expr = format!(
        "ts_rank(c.tsv, {or_query})\n             + (CASE WHEN c.tsv @@ plainto_tsquery('simple', $1) THEN 1 ELSE 0 END)"
    );
    let sql = match query_embedding {
        None => format!(
            "WITH {scoped_cte}\nSELECT c.id, c.doc_id, c.chunk_text, c.heading_path, c.chunk_hash,\n           {keyword_expr}\n             AS keyword_score,\n           d.source_path, d.title, d.category, d.language, d.tags\n    FROM agent_knowledge.chunks c\n    JOIN scoped_docs d ON d.id = c.doc_id\n    WHERE c.tsv @@ {or_query}\n    ORDER BY keyword_score DESC\n    LIMIT {sql_limit}"
        ),
        Some(_) => {
            idx += 1;
            let emb_param = idx;
            let k = scope::RRF_K;
            let n = scope::RRF_CANDIDATES.max(sql_limit);
            format!(
                "WITH {scoped_cte}, fts AS (\n  SELECT c.id,\n         {keyword_expr} AS score,\n         row_number() OVER (ORDER BY {keyword_expr} DESC, c.id) AS r\n  FROM agent_knowledge.chunks c\n  JOIN scoped_docs d ON d.id = c.doc_id\n  WHERE c.tsv @@ {or_query}\n  ORDER BY r\n  LIMIT {n}\n), vec AS (\n  SELECT c.id,\n         row_number() OVER (ORDER BY c.embedding <=> ${emb_param}::vector, c.id) AS r\n  FROM agent_knowledge.chunks c\n  JOIN scoped_docs d ON d.id = c.doc_id\n  WHERE c.embedding IS NOT NULL\n  ORDER BY r\n  LIMIT {n}\n)\nSELECT c.id, c.doc_id, c.chunk_text, c.heading_path, c.chunk_hash,\n       COALESCE(fts.score, 0)::float8 AS keyword_score,\n       COALESCE(1.0::float8/({k}+fts.r), 0)\n         + COALESCE(1.0::float8/({k}+vec.r), 0) AS rrf_score,\n       d.source_path, d.title, d.category, d.language, d.tags\nFROM fts\nFULL OUTER JOIN vec ON vec.id = fts.id\nJOIN agent_knowledge.chunks c ON c.id = COALESCE(fts.id, vec.id)\nJOIN scoped_docs d ON d.id = c.doc_id\nORDER BY rrf_score DESC, c.id\nLIMIT {sql_limit}"
            )
        }
    };
    let like_patterns = scope::scope_like_patterns(source_prefixes);
    let mut q = sqlx::query(&sql).bind(trimmed);
    if has_tags {
        q = q.bind(tags.to_vec());
    }
    q = q.bind(source_prefixes.to_vec()).bind(like_patterns);
    if has_cat {
        q = q.bind(category.to_string());
    }
    if has_lang {
        q = q.bind(language.to_string());
    }
    if let Some(emb) = query_embedding {
        q = q.bind(embed::vector_literal(emb));
    }
    let rows = if query_embedding.is_some() {
        // Same HNSW query-side tuning as scope::keyword_search: without
        // iterative scans the filtered vector leg can silently come back
        // (near-)empty once the HNSW index exists.
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL hnsw.ef_search = 100").execute(&mut *tx).await?;
        sqlx::query("SET LOCAL hnsw.iterative_scan = 'relaxed_order'").execute(&mut *tx).await?;
        let rows = q.fetch_all(&mut *tx).await?;
        tx.commit().await?;
        rows
    } else {
        q.fetch_all(pool).await?
    };
    Ok(rows
        .into_iter()
        .map(|r| {
            let keyword_score = r.try_get::<f64, _>("keyword_score").unwrap_or_else(|_| {
                r.try_get::<f32, _>("keyword_score").map(|v| v as f64).unwrap_or(0.0)
            });
            Cand {
                id: r.get("id"),
                doc_id: r.get("doc_id"),
                chunk_text: r.get("chunk_text"),
                heading_path: r.get::<Option<String>, _>("heading_path").unwrap_or_default(),
                keyword_score,
                // pure-FTS rows carry no rrf_score column -> rank by keyword.
                rank_score: r.try_get::<f64, _>("rrf_score").unwrap_or(keyword_score),
                source_path: r.get("source_path"),
                title: r.try_get("title").ok(),
                category: r.try_get("category").ok(),
                language: r.try_get("language").ok(),
                tags: r.try_get::<Vec<String>, _>("tags").unwrap_or_default(),
            }
        })
        .collect())
}

// Port of embedder.semanticRank scoring for the search endpoint: returns a map
// chunk-id -> semantic_score for the top-15 candidates (batched by 10; each
// batch asks the ranker for an index order; score = 1 - pos/total). On failure
// the batch contributes no scores (Node pushes them keyword-only = score 0).
async fn semantic_scores(st: &AppState, query: &str, top: &[&Cand]) -> HashMap<i64, f64> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    if st.cfg.disable_semantic_ranking || top.is_empty() {
        return scores;
    }
    let total = top.len().max(1) as f64;
    // KURT_RERANKER=local[-jina|-bge]: one local cross-encoder call over the
    // fused top block instead of the DeepSeek batches; same 1 - pos/total
    // scoring. Failure => empty map => callers keep the fused (RRF) order.
    if embed::local_rerank_enabled() {
        let docs: Vec<String> = top
            .iter()
            .map(|c| {
                let hp = if c.heading_path.is_empty() { "Top" } else { &c.heading_path };
                let t: String = c.chunk_text.chars().take(500).collect();
                format!("{hp}:\n{t}")
            })
            .collect();
        if let Some(order) = embed::rerank_local(query.to_string(), docs).await {
            for (pos, k) in order.into_iter().enumerate() {
                if k < top.len() {
                    scores.entry(top[k].id).or_insert(1.0 - pos as f64 / total);
                }
            }
        }
        return scores;
    }
    let mut pushed = 0usize;
    let batch_size = 10;
    let mut i = 0;
    while i < top.len() {
        let end = (i + batch_size).min(top.len());
        let batch = &top[i..end];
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
        if let Ok(order) = call_deepseek_ranker(st, &prompt).await {
            for k in order {
                if k < batch.len() {
                    let sem = 1.0 - (pushed as f64 / total);
                    scores.entry(batch[k].id).or_insert(sem);
                    pushed += 1;
                }
            }
        }
        i = end;
    }
    scores
}

fn dedup_ranked_by_doc(
    ranked: Vec<(usize, f64, f64)>,
    cands: &[Cand],
) -> Vec<(usize, f64, f64)> {
    let mut seen = std::collections::HashSet::new();
    ranked
        .into_iter()
        .filter(|(i, _, _)| seen.insert(cands[*i].doc_id))
        .collect()
}

fn result_item(c: &Cand, semantic: f64, hybrid: f64) -> Value {
    json!({
        "id": c.id,
        "doc_id": c.doc_id,
        "chunk_text": c.chunk_text,
        "heading_path": c.heading_path,
        "keyword_score": c.keyword_score,
        "semantic_score": semantic,
        "hybrid_score": hybrid,
        "document": doc_json(c),
    })
}

pub async fn knowledge_search(State(st): State<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    let started = std::time::Instant::now();
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let query = body.get("query").and_then(|v| v.as_str()).unwrap_or("");
    if query.is_empty() {
        return err(StatusCode::BAD_REQUEST, "query is required");
    }
    let project_raw = body.get("project").and_then(|v| v.as_str()).unwrap_or("");
    let canonical = canonical_project_name(&st.cfg, project_raw);
    let tags: Vec<String> = body
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let category = body.get("category").and_then(|v| v.as_str()).unwrap_or("");
    let language = body.get("language").and_then(|v| v.as_str()).unwrap_or("");
    let fast = body.get("fast").and_then(|v| v.as_bool()).unwrap_or(false);
    let dedup_by_doc = body
        .get("dedup_by_doc")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let (limit, offset, sql_limit) = clamp_search_window(
        body.get("limit").and_then(|v| v.as_u64()),
        body.get("offset").and_then(|v| v.as_u64()),
    );

    let scope = if canonical.is_empty() {
        match scope::resolve_all_scopes(&st.pool, &st.cfg, tags, st.auth.project_names_for(&ctx)).await {
            Ok(s) => s,
            Err(e) => {
                let status = if e.code == "KURT_DB" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::BAD_REQUEST };
                return (status, Json(json!({ "error": e.message, "code": e.code }))).into_response();
            }
        }
    } else {
        if !st.auth.can_access_project(&st.cfg, &ctx, &canonical) {
            return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
        }
        match scope::resolve_scope(&st.pool, &st.cfg, &canonical, tags).await {
            Ok(s) => s,
            Err(e) => {
                let status = if e.code == "KURT_DB" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::BAD_REQUEST };
                return (status, Json(json!({ "error": e.message, "code": e.code }))).into_response();
            }
        }
    };

    // Hybrid RRF: embed the query locally; None (disabled/failed) keeps the
    // pure-FTS candidate query, byte-identical behavior to before.
    let query_emb = embed::embed_query(query).await;
    let cands = match full_keyword_search(
        &st.pool,
        query,
        &scope.tags,
        &scope.source_prefixes,
        category,
        language,
        query_emb.as_deref(),
        sql_limit,
    )
    .await
    {
        Ok(c) => c,
        Err(e) if query_emb.is_some() => {
            // Hybrid failure must not fail the request: retry pure FTS,
            // which is the exact pre-embedding behavior.
            crate::log_err("knowledge_search hybrid failed, falling back to FTS", &e);
            match full_keyword_search(&st.pool, query, &scope.tags, &scope.source_prefixes, category, language, None, sql_limit).await {
                Ok(c) => c,
                Err(e) => {
                    crate::log_err("knowledge_search", &e);
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
                }
            }
        }
        Err(e) => {
            crate::log_err("knowledge_search", &e);
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
        }
    };
    let total = cands.len();

    // semantic ranking on the fused top block (20 for the one-shot local
    // cross-encoder, 15 for the batched DeepSeek path as before);
    // hybrid = kw*0.3 + sem*0.7, re-sort ranked block; append rest
    let top_n = if embed::local_rerank_enabled() { 20 } else { 15 };
    let sem_scores = if fast {
        HashMap::new()
    } else {
        let top: Vec<&Cand> = cands.iter().take(top_n).collect();
        semantic_scores(&st, query.trim(), &top).await
    };

    let mut ranked: Vec<(usize, f64, f64)> = Vec::new(); // (index, semantic, hybrid)
    if !sem_scores.is_empty() {
        // top block with hybrid, sorted desc; then rest in candidate order
        let mut head: Vec<(usize, f64, f64)> = cands
            .iter()
            .take(top_n)
            .enumerate()
            .map(|(i, c)| {
                let sem = *sem_scores.get(&c.id).unwrap_or(&0.0);
                (i, sem, c.keyword_score * 0.3 + sem * 0.7)
            })
            .collect();
        head.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        let mut rest: Vec<(usize, f64, f64)> = cands
            .iter()
            .enumerate()
            .skip(top_n)
            .map(|(i, c)| (i, 0.0, c.rank_score))
            .collect();
        rest.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        ranked.extend(head);
        ranked.extend(rest);
    } else {
        ranked = cands
            .iter()
            .enumerate()
            .map(|(i, c)| (i, 0.0, c.rank_score))
            .collect();
    }

    let ranked = if dedup_by_doc {
        dedup_ranked_by_doc(ranked, &cands)
    } else {
        ranked
    };
    let total = if dedup_by_doc { ranked.len() } else { total };

    // Fase 4: fire-and-forget query-log. top_score = topkandidatens rangerings-
    // score (hybrid naar semantisk ranking koerte, ellers rank_score/RRF) —
    // uafhaengig af offset/limit-pagineringen.
    let top_score = ranked.first().map(|(_, _, s)| *s);
    crate::query_log::log_query(&st, "search", query, project_raw, &ctx.digest, total as i64, top_score, started.elapsed().as_millis());

    let paged: Vec<Value> = ranked
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(i, sem, hyb)| result_item(&cands[i], sem, hyb))
        .collect();

    Json(json!({ "results": paged, "total": total })).into_response()
}

pub async fn knowledge_view(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let source_path = q.get("path").map(|s| s.as_str()).unwrap_or("");
    if source_path.is_empty() {
        return err(StatusCode::BAD_REQUEST, "path is required");
    }
    let project = canonical_project_name(&st.cfg, q.get("project").map(|s| s.as_str()).unwrap_or(""));
    if project.is_empty() {
        return err(StatusCode::BAD_REQUEST, "project is required");
    }
    if !st.auth.can_access_project(&st.cfg, &ctx, &project) {
        return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
    }
    let scope = match scope::resolve_scope(&st.pool, &st.cfg, &project, vec![]).await {
        Ok(s) => s,
        Err(e) => {
            let status = if e.code == "KURT_DB" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::BAD_REQUEST };
            return (status, Json(json!({ "error": e.message, "code": e.code }))).into_response();
        }
    };
    if !scope::source_path_in_scope(&scope, source_path) {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Document not found" }))).into_response();
    }
    // getDocument
    let doc = match sqlx::query("SELECT * FROM agent_knowledge.documents WHERE source_path = $1")
        .bind(source_path)
        .fetch_optional(&st.pool)
        .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "Document not found" }))).into_response(),
        Err(e) => {
            crate::log_err("knowledge_view doc", &e);
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
        }
    };
    let doc_id: i64 = doc.get("id");
    let document = crate::pg_row_to_json(&doc);
    let chunks = match sqlx::query(
        "SELECT id, chunk_index, heading_path, chunk_text, char_count, created_at\n     FROM agent_knowledge.chunks WHERE doc_id = $1 ORDER BY chunk_index",
    )
    .bind(doc_id)
    .fetch_all(&st.pool)
    .await
    {
        Ok(rows) => rows.iter().map(crate::pg_row_to_json).collect::<Vec<_>>(),
        Err(e) => {
            crate::log_err("knowledge_view chunks", &e);
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response();
        }
    };
    Json(json!({ "document": document, "chunks": chunks })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_search_window_bounds_limit_offset_and_sql_limit() {
        assert_eq!(clamp_search_window(None, None), (20, 0, 50));
        assert_eq!(clamp_search_window(Some(0), Some(0)), (1, 0, 50));
        assert_eq!(clamp_search_window(Some(500), Some(0)), (50, 0, 50));
        assert_eq!(clamp_search_window(Some(30), Some(60)), (30, 60, 90));
        assert_eq!(clamp_search_window(Some(50), Some(999)), (50, 200, 250));
    }

    #[test]
    fn dedup_ranked_by_doc_keeps_best_chunk_per_document() {
        let mk = |id, doc_id| Cand {
            id,
            doc_id,
            chunk_text: String::new(),
            heading_path: String::new(),
            keyword_score: 0.0,
            rank_score: 0.0,
            source_path: String::new(),
            title: None,
            category: None,
            language: None,
            tags: vec![],
        };
        let cands = vec![mk(1, 10), mk(2, 10), mk(3, 20), mk(4, 10), mk(5, 30)];
        let ranked = vec![
            (0, 0.9, 0.9),
            (1, 0.8, 0.8),
            (2, 0.7, 0.7),
            (3, 0.6, 0.6),
            (4, 0.5, 0.5),
        ];
        let deduped = dedup_ranked_by_doc(ranked, &cands);
        let picked: Vec<usize> = deduped.into_iter().map(|(i, _, _)| cands[i].id as usize).collect();
        assert_eq!(picked, vec![1, 3, 5]);
    }
}
