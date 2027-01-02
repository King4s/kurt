// Local embeddings for hybrid search: intfloat/multilingual-e5-small (384 dims,
// cosine) via fastembed/ONNX, CPU-only. E5 is an asymmetric retrieval model and
// REQUIRES prefixes: "passage: <text>" at indexing time, "query: <text>" at
// search time — without them quality collapses.
//
// Ops contract:
// - KURT_DISABLE_EMBEDDINGS=1  -> kill switch; embed_* return None, everything
//   falls back to plain FTS (mirrors KURT_DISABLE_SEMANTIC_RANKING style).
// - KURT_EMBED_CACHE           -> HF-hub model cache dir (default /models,
//   mounted from ./models). First start with an empty
//   dir downloads once (~465MB); afterwards fully offline.
// - ORT_DYLIB_PATH             -> must point at libonnxruntime.so.1.29.0
//   (set in the docker image; fastembed is built with ort-load-dynamic).
// - Model load takes ~6s warm, so init_background() warms it at startup instead
//   of on the first request. A failed load logs once and degrades to FTS-only.
use fastembed::{
    EmbeddingModel, RerankInitOptions, RerankerModel, TextEmbedding, TextInitOptions, TextRerank,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use crate::{err, log_err, require_admin, AppState};

const PASSAGE_PREFIX: &str = "passage: ";
const QUERY_PREFIX: &str = "query: ";
/// Measured sweet spot on the 8-core EPYC (embed-bench 2026-08-29).
const EMBED_BATCH: usize = 32;
const QUERY_CACHE_CAP: usize = 256;
const QUERY_CACHE_TTL: Duration = Duration::from_secs(300);

struct QueryEmbedCache {
    map: HashMap<String, (Vec<f32>, Instant, u64)>,
    tick: u64,
    cap: usize,
    ttl: Duration,
}

impl QueryEmbedCache {
    fn new(cap: usize, ttl: Duration) -> Self {
        Self {
            map: HashMap::new(),
            tick: 0,
            cap: cap.max(1),
            ttl,
        }
    }

    fn get(&mut self, key: &str, now: Instant) -> Option<Vec<f32>> {
        let expired = self
            .map
            .get(key)
            .map(|(_, at, _)| now.saturating_duration_since(*at) >= self.ttl)
            .unwrap_or(false);
        if expired {
            self.map.remove(key);
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.map.get_mut(key)?;
        entry.2 = tick;
        Some(entry.0.clone())
    }

    fn insert(&mut self, key: String, vec: Vec<f32>, now: Instant) {
        let ttl = self.ttl;
        self.map
            .retain(|_, (_, at, _)| now.saturating_duration_since(*at) < ttl);
        if !self.map.contains_key(&key) && self.map.len() >= self.cap {
            if let Some(evict_key) = self
                .map
                .iter()
                .min_by_key(|(_, (_, _, used))| *used)
                .map(|(k, _)| k.clone())
            {
                self.map.remove(&evict_key);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.map.insert(key, (vec, now, self.tick));
    }
}

static QUERY_CACHE: OnceLock<Mutex<QueryEmbedCache>> = OnceLock::new();
static QUERY_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static QUERY_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

fn query_cache() -> &'static Mutex<QueryEmbedCache> {
    QUERY_CACHE.get_or_init(|| Mutex::new(QueryEmbedCache::new(QUERY_CACHE_CAP, QUERY_CACHE_TTL)))
}

/// Returns live query-embedding cache telemetry for `/api/agent/telemetry`.
pub fn query_cache_stats() -> Value {
    let hits = QUERY_CACHE_HITS.load(Ordering::Relaxed);
    let misses = QUERY_CACHE_MISSES.load(Ordering::Relaxed);
    let entries = query_cache().lock().map(|c| c.map.len()).unwrap_or(0);
    let total = hits.saturating_add(misses);
    let hit_rate_pct = if total == 0 {
        0.0
    } else {
        (hits as f64 / total as f64) * 100.0
    };
    json!({
        "hits": hits,
        "misses": misses,
        "entries": entries,
        "capacity": QUERY_CACHE_CAP,
        "hit_rate_pct": (hit_rate_pct * 10.0).round() / 10.0,
    })
}

pub fn embeddings_disabled() -> bool {
    crate::config::env_str("KURT_DISABLE_EMBEDDINGS") == "1"
}

fn cache_dir() -> String {
    let v = crate::config::env_str("KURT_EMBED_CACHE");
    if v.is_empty() {
        "/models".to_string()
    } else {
        v
    }
}

// Lazy global. `None` inside the OnceLock = load failed (or will never be
// attempted); cached so a broken environment logs once instead of per request.
static EMBEDDER: OnceLock<Option<Mutex<TextEmbedding>>> = OnceLock::new();

fn embedder() -> Option<&'static Mutex<TextEmbedding>> {
    EMBEDDER
        .get_or_init(|| {
            let t0 = std::time::Instant::now();
            match TextEmbedding::try_new(
                TextInitOptions::new(EmbeddingModel::MultilingualE5Small)
                    .with_cache_dir(cache_dir().into())
                    .with_show_download_progress(false),
            ) {
                Ok(m) => {
                    eprintln!(
                        "[kurt-api] embedding model multilingual-e5-small loaded in {:?}",
                        t0.elapsed()
                    );
                    Some(Mutex::new(m))
                }
                Err(e) => {
                    log_err("embed: model load failed, falling back to FTS-only", &e);
                    None
                }
            }
        })
        .as_ref()
}

/// Warm the model off the request path (load is ~6s warm, longer on first
/// download). Call once from main() after startup.
pub fn init_background() {
    if embeddings_disabled() {
        eprintln!("[kurt-api] embeddings disabled (KURT_DISABLE_EMBEDDINGS=1)");
        return;
    }
    tokio::task::spawn_blocking(|| {
        let _ = embedder();
    });
}

/// Embed passages for indexing (adds the required "passage: " prefix).
/// None => embeddings unavailable/disabled; callers must treat that as
/// "leave embedding NULL and carry on" (FTS still works, backfill catches up).
pub async fn embed_passages(texts: Vec<String>) -> Option<Vec<Vec<f32>>> {
    if embeddings_disabled() || texts.is_empty() {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let m = embedder()?;
        let prefixed: Vec<String> = texts.iter().map(|t| format!("{PASSAGE_PREFIX}{t}")).collect();
        let mut guard = m.lock().ok()?;
        match guard.embed(prefixed, Some(EMBED_BATCH)) {
            Ok(v) => Some(v),
            Err(e) => {
                log_err("embed_passages", &e);
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// Embed a search query (adds the required "query: " prefix) with a bounded
/// LRU/TTL cache and double-checked locking so concurrent hook calls sharing
/// the same query string only run ONNX inference once.
/// None => fall back to plain FTS.
pub async fn embed_query(text: &str) -> Option<Vec<f32>> {
    let trimmed = text.trim();
    if embeddings_disabled() || trimmed.is_empty() {
        return None;
    }
    let cache_key = trimmed.to_string();
    if let Ok(mut c) = query_cache().lock() {
        if let Some(hit) = c.get(&cache_key, Instant::now()) {
            QUERY_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
            return Some(hit);
        }
    }
    let owned = format!("{QUERY_PREFIX}{trimmed}");
    tokio::task::spawn_blocking(move || {
        let m = embedder()?;
        let mut guard = m.lock().ok()?;
        // Re-check after acquiring the ONNX mutex so concurrent identical
        // queries (e.g. hook-context /decisions + /knowledge/search) reuse it.
        if let Ok(mut c) = query_cache().lock() {
            if let Some(hit) = c.get(&cache_key, Instant::now()) {
                QUERY_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
                return Some(hit);
            }
        }
        QUERY_CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
        match guard.embed(vec![owned], None) {
            Ok(mut v) => {
                let emb = v.pop()?;
                if let Ok(mut c) = query_cache().lock() {
                    c.insert(cache_key, emb.clone(), Instant::now());
                }
                Some(emb)
            }
            Err(e) => {
                log_err("embed_query", &e);
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

// ---- local cross-encoder rerank (fused top-20) ----------------------------
//
// Selector: KURT_RERANKER env.
//   ""/"deepseek"  -> DeepSeek LLM rerank (today's behavior; the scout's
//                     benchmark on this 8-core EPYC measured local
//                     BGE-reranker-v2-m3 at 30.5s for top-20, which
//                     disqualifies local rerank from the default query path).
//   "local"/"local-jina" -> jinaai/jina-reranker-v2-base-multilingual (~278M
//                     params, roughly half of BGE — still seconds per query
//                     on CPU; opt-in only).
//   "local-bge"    -> rozgo/bge-reranker-v2-m3 (the benchmarked one).
// KURT_DISABLE_SEMANTIC_RANKING=1 still short-circuits every reranker (the
// callers check st.cfg.disable_semantic_ranking before calling in here).
// First use with a cold cache downloads the model into KURT_EMBED_CACHE.

fn local_rerank_model() -> Option<RerankerModel> {
    match crate::config::env_str("KURT_RERANKER").as_str() {
        "local" | "local-jina" => Some(RerankerModel::JINARerankerV2BaseMultiligual),
        "local-bge" => Some(RerankerModel::BGERerankerV2M3),
        _ => None,
    }
}

/// True when the local cross-encoder should replace the DeepSeek rerank calls.
pub fn local_rerank_enabled() -> bool {
    local_rerank_model().is_some()
}

// Same lazy-global pattern as EMBEDDER: `None` inside = load failed, logged once.
static RERANKER: OnceLock<Option<Mutex<TextRerank>>> = OnceLock::new();

fn reranker() -> Option<&'static Mutex<TextRerank>> {
    RERANKER
        .get_or_init(|| {
            let model = local_rerank_model()?;
            let t0 = std::time::Instant::now();
            match TextRerank::try_new(
                RerankInitOptions::new(model.clone())
                    .with_cache_dir(cache_dir().into())
                    .with_show_download_progress(false),
            ) {
                Ok(m) => {
                    eprintln!("[kurt-api] reranker {model} loaded in {:?}", t0.elapsed());
                    Some(Mutex::new(m))
                }
                Err(e) => {
                    log_err("rerank: model load failed, keeping fused (RRF) order", &e);
                    None
                }
            }
        })
        .as_ref()
}

/// Rerank `documents` against `query` with the local cross-encoder.
/// Returns indices into `documents`, best first. None => unavailable or
/// failed; callers keep their existing (RRF/keyword) order — same silent
/// fallback contract as the DeepSeek path.
pub async fn rerank_local(query: String, documents: Vec<String>) -> Option<Vec<usize>> {
    if documents.is_empty() || !local_rerank_enabled() {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let m = reranker()?;
        let mut guard = m.lock().ok()?;
        match guard.rerank(query, &documents, false, None) {
            // fastembed returns results already sorted by score desc.
            Ok(res) => Some(res.into_iter().map(|r| r.index).collect()),
            Err(e) => {
                log_err("rerank_local", &e);
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// pgvector text literal: "[0.1,0.2,...]" — bound as text and cast with
/// `::vector` in SQL (keeps us off an extra pgvector crate dependency).
pub fn vector_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 10 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        // f32 Display round-trips; pgvector parses plain decimal/scientific.
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

/// Batch-update chunk embeddings by id. Ids and literals must be parallel.
pub async fn update_chunk_embeddings(
    pool: &sqlx::PgPool,
    ids: &[i64],
    literals: &[String],
) -> Result<u64, sqlx::Error> {
    if ids.is_empty() || ids.len() != literals.len() {
        return Ok(0);
    }
    let res = sqlx::query(
        r#"UPDATE agent_knowledge.chunks AS c
           SET embedding = u.emb::vector
           FROM (SELECT unnest($1::bigint[]) AS id, unnest($2::text[]) AS emb) AS u
           WHERE c.id = u.id"#,
    )
    .bind(ids)
    .bind(literals)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

// HNSW index built once the column is fully populated (build-after-data is the
// fast path; see migrations/0003_embedding_index.sql for the on-record copy).
const HNSW_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_chunks_embedding_hnsw \
    ON agent_knowledge.chunks USING hnsw (embedding vector_cosine_ops) \
    WITH (m = 16, ef_construction = 64)";

// POST /api/agent/knowledge/embed-backfill  {batch_size?, max_batches?}
// Admin-gated. Embeds chunks WHERE embedding IS NULL in batches, committing per
// batch, and returns {embedded, remaining}. When remaining hits 0 it creates
// the HNSW index (idempotent). Callers loop until remaining == 0.
pub async fn embed_backfill(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if let Err(r) = require_admin(&st, &headers) {
        return r;
    }
    if embeddings_disabled() {
        return err(
            StatusCode::CONFLICT,
            "embeddings are disabled (KURT_DISABLE_EMBEDDINGS=1)",
        );
    }
    let b = body.map(|j| j.0).unwrap_or(json!({}));
    let batch_size = b
        .get("batch_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(64)
        .clamp(1, 512) as i64;
    // Default keeps one HTTP call comfortably under proxy timeouts (~640 chunks
    // ≈ 35s at the measured 18 chunks/s); loop the endpoint for a full backfill.
    let max_batches = b
        .get("max_batches")
        .and_then(|v| v.as_u64())
        .unwrap_or(10)
        .clamp(1, 10_000);

    let mut embedded: u64 = 0;
    for _ in 0..max_batches {
        let rows: Vec<(i64, String)> = match sqlx::query_as(
            "SELECT id, chunk_text FROM agent_knowledge.chunks WHERE embedding IS NULL ORDER BY id LIMIT $1",
        )
        .bind(batch_size)
        .fetch_all(&st.pool)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                log_err("embed_backfill select", &e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
        };
        if rows.is_empty() {
            break;
        }
        let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
        let texts: Vec<String> = rows.into_iter().map(|(_, t)| t).collect();
        let embs = match embed_passages(texts).await {
            Some(e) if e.len() == ids.len() => e,
            _ => {
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "embedding batch failed (model unavailable?) — nothing lost, retry later",
                );
            }
        };
        let literals: Vec<String> = embs.iter().map(|e| vector_literal(e)).collect();
        match update_chunk_embeddings(&st.pool, &ids, &literals).await {
            Ok(n) => embedded += n,
            Err(e) => {
                log_err("embed_backfill update", &e);
                return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
            }
        }
    }

    let remaining: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_knowledge.chunks WHERE embedding IS NULL",
    )
    .fetch_one(&st.pool)
    .await
    {
        Ok(n) => n,
        Err(e) => {
            log_err("embed_backfill count", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
        }
    };

    let mut index_created = false;
    if remaining == 0 {
        match sqlx::query(HNSW_INDEX_SQL).execute(&st.pool).await {
            Ok(_) => index_created = true,
            Err(e) => log_err("embed_backfill hnsw index", &e),
        }
    }

    Json(json!({
        "embedded": embedded,
        "remaining": remaining,
        "index_created": index_created
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_literal_format() {
        assert_eq!(vector_literal(&[1.0, -0.5, 0.25]), "[1,-0.5,0.25]");
        assert_eq!(vector_literal(&[]), "[]");
    }

    #[test]
    fn query_cache_hits_and_updates_lru() {
        let t0 = Instant::now();
        let mut cache = QueryEmbedCache::new(2, Duration::from_secs(60));
        cache.insert("a".into(), vec![1.0], t0);
        cache.insert("b".into(), vec![2.0], t0);
        assert_eq!(cache.get("a", t0), Some(vec![1.0]));
        // Inserting "c" must evict "b" (least recently used), keeping "a".
        cache.insert("c".into(), vec![3.0], t0);
        assert_eq!(cache.get("b", t0), None);
        assert_eq!(cache.get("a", t0), Some(vec![1.0]));
        assert_eq!(cache.get("c", t0), Some(vec![3.0]));
    }

    #[test]
    fn query_cache_expires_after_ttl() {
        let t0 = Instant::now();
        let mut cache = QueryEmbedCache::new(4, Duration::from_millis(50));
        cache.insert("k".into(), vec![0.5], t0);
        assert_eq!(cache.get("k", t0 + Duration::from_millis(10)), Some(vec![0.5]));
        assert_eq!(cache.get("k", t0 + Duration::from_millis(60)), None);
    }

    #[test]
    fn query_cache_evicts_least_recently_used() {
        let t0 = Instant::now();
        let mut cache = QueryEmbedCache::new(3, Duration::from_secs(60));
        cache.insert("k1".into(), vec![1.0], t0);
        cache.insert("k2".into(), vec![2.0], t0);
        cache.insert("k3".into(), vec![3.0], t0);
        cache.insert("k4".into(), vec![4.0], t0);
        assert_eq!(cache.get("k1", t0), None);
        assert_eq!(cache.get("k2", t0), Some(vec![2.0]));
        assert_eq!(cache.get("k3", t0), Some(vec![3.0]));
        assert_eq!(cache.get("k4", t0), Some(vec![4.0]));
    }
}
