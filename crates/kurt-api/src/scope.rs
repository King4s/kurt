// Port of api/knowledge/context.js scope resolution + search.js FTS.
// SQL is preserved verbatim from the Node source for byte-identical results.
use crate::config::{canonical_project_name, Config};
use sqlx::{PgPool, Row};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PROJECTS_CACHE_TTL: Duration = Duration::from_secs(60);
type ProjectsCacheEntry = (Instant, Vec<(String, Option<String>)>);
static PROJECTS_CACHE: OnceLock<Mutex<Option<ProjectsCacheEntry>>> = OnceLock::new();

fn projects_cache() -> &'static Mutex<Option<ProjectsCacheEntry>> {
    PROJECTS_CACHE.get_or_init(|| Mutex::new(None))
}

/// Invalidates the cached `agent_projects` listing after project mutations.
pub fn invalidate_project_cache() {
    if let Ok(mut g) = projects_cache().lock() {
        *g = None;
    }
}

async fn load_projects_cached(pool: &PgPool) -> Result<Vec<(String, Option<String>)>, KurtScopeError> {
    let now = Instant::now();
    if let Ok(g) = projects_cache().lock() {
        if let Some((at, rows)) = g.as_ref() {
            if now.saturating_duration_since(*at) < PROJECTS_CACHE_TTL {
                return Ok(rows.clone());
            }
        }
    }
    let rows = sqlx::query("SELECT name, path FROM agent_projects ORDER BY name")
        .fetch_all(pool)
        .await
        .map_err(|_| KurtScopeError::new("KURT_DB", "database error"))?;
    let parsed: Vec<(String, Option<String>)> = rows
        .into_iter()
        .map(|r| (r.get("name"), r.get("path")))
        .collect();
    if let Ok(mut g) = projects_cache().lock() {
        *g = Some((Instant::now(), parsed.clone()));
    }
    Ok(parsed)
}

/// Escapes SQL LIKE wildcards (`\`, `%`, `_`) and appends `/%` for prefix matching.
pub fn escape_like_prefix(prefix: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + 4);
    for ch in prefix.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out.push_str("/%");
    out
}

/// Builds escaped `LIKE ANY` patterns (`<prefix>/%`) matching `source_prefixes`.
pub fn scope_like_patterns(prefixes: &[String]) -> Vec<String> {
    prefixes.iter().map(|p| escape_like_prefix(p)).collect()
}

pub struct KurtScopeError {
    pub code: &'static str,
    pub message: String,
}

impl KurtScopeError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

fn is_absolute(p: &str) -> bool {
    p.starts_with('/')
}

// path.resolve-ish: collapse . and .. and duplicate slashes for an absolute path.
fn resolve_abs(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            seg => out.push(seg),
        }
    }
    format!("/{}", out.join("/"))
}

pub fn source_scope_for_path(cfg: &Config, project_path: &str) -> Result<String, KurtScopeError> {
    let raw = project_path.trim();
    if !is_absolute(raw) {
        return Err(KurtScopeError::new("KURT_PROJECT_PATH_INVALID", "project path must be absolute"));
    }
    let normalized = resolve_abs(raw);
    for ir in &cfg.ingest_roots {
        let in_root = if normalized.len() <= 4096 && ir.root.len() <= 4096 {
            crate::fang_path_scope::path_matches_scope_prefix(normalized.as_bytes(), ir.root.as_bytes())
        } else {
            normalized == ir.root || normalized.starts_with(&format!("{}/", ir.root))
        };
        if !in_root {
            continue;
        }
        // path.relative(root, normalized) split on '/'
        let rel = normalized.strip_prefix(&ir.root).unwrap_or("").trim_start_matches('/');
        let mut parts: Vec<String> = Vec::new();
        if !ir.source_prefix.is_empty() {
            parts.push(ir.source_prefix.clone());
        }
        for seg in rel.split('/').filter(|s| !s.is_empty()) {
            parts.push(seg.to_string());
        }
        let source_prefix = parts.join("/").to_lowercase();
        if source_prefix.is_empty() {
            return Err(KurtScopeError::new(
                "KURT_PROJECT_PATH_TOO_BROAD",
                "project path must identify a directory below an ingest root",
            ));
        }
        return Ok(source_prefix);
    }
    Err(KurtScopeError::new("KURT_PROJECT_PATH_INVALID", "project path is outside configured ingest roots"))
}

pub struct Scope {
    pub project: String,
    pub source_prefixes: Vec<String>,
    pub tags: Vec<String>,
}

fn dedup(v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.into_iter().filter(|x| seen.insert(x.clone())).collect()
}

pub async fn resolve_all_scopes(
    pool: &PgPool,
    cfg: &Config,
    tags: Vec<String>,
    allowed_projects: Option<Vec<String>>,
) -> Result<Scope, KurtScopeError> {
    let all_rows = load_projects_cached(pool).await?;
    let rows: Vec<(String, Option<String>)> = match &allowed_projects {
        None => all_rows,
        Some(list) => all_rows
            .into_iter()
            .filter(|(name, _)| list.iter().any(|allowed| allowed == name))
            .collect(),
    };

    let mut prefixes = Vec::new();
    for (name, path) in rows {
        let project_path = path.unwrap_or_default();
        let project_path = project_path.trim();
        if project_path.is_empty() {
            continue;
        }
        if let Ok(p) = source_scope_for_path(cfg, project_path) {
            prefixes.push(p);
        }
        if let Some(extra) = cfg.extra_project_paths.get(&name) {
            for e in extra {
                if let Ok(p) = source_scope_for_path(cfg, e) {
                    prefixes.push(p);
                }
            }
        }
    }
    if prefixes.is_empty() {
        return Err(KurtScopeError::new(
            "KURT_NO_SEARCHABLE_PROJECT",
            "no registered project has a searchable source path",
        ));
    }
    let unique = dedup(prefixes);
    Ok(Scope { project: String::new(), source_prefixes: unique, tags: clean_tags(tags) })
}

/// Build the final Scope for a resolved project row.
fn scope_from_row(
    cfg: &Config,
    name: &str,
    path: Option<String>,
    tags: Vec<String>,
) -> Result<Scope, KurtScopeError> {
    let project_path = path.unwrap_or_default();
    let project_path = project_path.trim();
    if project_path.is_empty() {
        return Err(KurtScopeError::new("KURT_PROJECT_PATH_REQUIRED", "project has no registered source path"));
    }
    let base = source_scope_for_path(cfg, project_path)?;
    let mut prefixes = vec![base];
    if let Some(extra) = cfg.extra_project_paths.get(name) {
        for e in extra {
            if let Ok(p) = source_scope_for_path(cfg, e) {
                prefixes.push(p);
            }
        }
    }
    Ok(Scope { project: name.to_string(), source_prefixes: dedup(prefixes), tags: clean_tags(tags) })
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Closest registered project names (searchable ones only), for error hints.
fn nearest_project_names(all: &[(String, Option<String>)], needle: &str) -> Vec<String> {
    let needle_lc = needle.to_lowercase();
    let mut scored: Vec<(usize, String)> = all
        .iter()
        .filter(|(_, p)| p.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()))
        .map(|(name, _)| (levenshtein(&needle_lc, &name.to_lowercase()), name.clone()))
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(3).map(|(_, n)| n).collect()
}

pub async fn resolve_scope(
    pool: &PgPool,
    cfg: &Config,
    project: &str,
    tags: Vec<String>,
) -> Result<Scope, KurtScopeError> {
    let project_name = project.trim();
    if project_name.is_empty() {
        return Err(KurtScopeError::new("KURT_PROJECT_REQUIRED", "project is required"));
    }

    let all = load_projects_cached(pool).await?;

    // (1) exact match
    if let Some((name, path)) = all.iter().find(|(n, _)| n == project_name) {
        return scope_from_row(cfg, name, path.clone(), tags);
    }
    // (2) case-insensitive match
    if let Some((name, path)) = all.iter().find(|(n, _)| n.eq_ignore_ascii_case(project_name)) {
        return scope_from_row(cfg, name, path.clone(), tags);
    }
    // (3) alias map (callers usually canonicalize already; retry here in case they did not)
    let canonical = canonical_project_name(cfg, project_name);
    if canonical != project_name {
        if let Some((name, path)) = all.iter().find(|(n, _)| n == &canonical) {
            return scope_from_row(cfg, name, path.clone(), tags);
        }
        if let Some((name, path)) = all.iter().find(|(n, _)| n.eq_ignore_ascii_case(&canonical)) {
            return scope_from_row(cfg, name, path.clone(), tags);
        }
    }
    // (4) fuzzy substring match on name — only rows with a usable path count.
    let needle_lc = project_name.to_lowercase();
    let fuzzy: Vec<&(String, Option<String>)> = all
        .iter()
        .filter(|(name, path)| {
            path.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
                && name.to_lowercase().contains(&needle_lc)
        })
        .take(10)
        .collect();

    match fuzzy.len() {
        1 => {
            let (name, path) = fuzzy[0];
            scope_from_row(cfg, name, path.clone(), tags)
        }
        0 => {
            let nearest = nearest_project_names(&all, project_name);
            let message = if nearest.is_empty() {
                "project is not registered".to_string()
            } else {
                format!("project is not registered (closest matches: {})", nearest.join(", "))
            };
            Err(KurtScopeError::new("KURT_PROJECT_NOT_FOUND", message))
        }
        _ => {
            let names: Vec<String> = fuzzy.iter().map(|(n, _)| n.clone()).collect();
            Err(KurtScopeError::new(
                "KURT_PROJECT_AMBIGUOUS",
                format!("project name matches multiple registered projects: {}", names.join(", ")),
            ))
        }
    }
}

fn clean_tags(tags: Vec<String>) -> Vec<String> {
    tags.into_iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect()
}

// OR_QUERY from search.js — derived from the parsed tsquery, never raw input.
pub const OR_QUERY: &str = "replace(nullif(plainto_tsquery('simple', $1)::text, ''), '&', '|')::tsquery";

pub struct SearchHit {
    pub source_path: String,
    pub heading_path: String,
    pub chunk_text: String,
}

/// RRF constant (standard k=60) and per-leg candidate depth for hybrid fusion.
pub const RRF_K: i64 = 60;
pub const RRF_CANDIDATES: i64 = 50;

// Keyword FTS from search.js hybridSearch. (semanticRank re-ranks in main.rs.)
// When a query embedding is supplied (embeddings enabled AND embed_query
// succeeded) the FTS leg is fused with a cosine (pgvector) leg via Reciprocal
// Rank Fusion: score = 1/(60+fts_rank) + 1/(60+vec_rank), FULL OUTER JOIN on
// chunk id. With `query_embedding = None` the SQL is the pure-FTS query,
// byte-identical in behavior to before (silent fallback).
pub async fn keyword_search(
    pool: &PgPool,
    query: &str,
    tags: &[String],
    source_prefixes: &[String],
    limit: i64,
    query_embedding: Option<&[f32]>,
) -> Result<Vec<SearchHit>, sqlx::Error> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    // Materialize matching documents ONCE using sargable LIKE ANY instead of
    // repeating `unnest` + `left(lower(...))` per candidate row in FTS and HNSW.
    let mut doc_filters: Vec<String> = vec![
        "lower(d.source_path) !~ '(^|/)(releases?|backups?|artifacts?|archives?)(/|$)'".to_string(),
    ];
    let mut idx = 1; // $1 is query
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
    let scoped_cte = format!(
        "scoped_docs AS MATERIALIZED (\n  SELECT d.id, d.source_path, d.title, d.category, d.language, d.tags\n  FROM agent_knowledge.documents d\n  WHERE {}\n)",
        doc_filters.join("\n    AND ")
    );
    let sql = match query_embedding {
        None => format!(
            "WITH {scoped_cte}\nSELECT c.id, c.doc_id, c.chunk_text, c.heading_path, c.chunk_hash,\n           ts_rank(c.tsv, {OR_QUERY})\n             + (CASE WHEN c.tsv @@ plainto_tsquery('simple', $1) THEN 1 ELSE 0 END)\n             AS keyword_score,\n           d.source_path, d.title, d.category, d.language, d.tags\n    FROM agent_knowledge.chunks c\n    JOIN scoped_docs d ON d.id = c.doc_id\n    WHERE c.tsv @@ {OR_QUERY}\n    ORDER BY keyword_score DESC\n    LIMIT {}",
            limit.max(1)
        ),
        Some(_) => {
            idx += 1;
            let emb_param = idx;
            format!(
                "WITH {scoped_cte}, fts AS (\n  SELECT c.id,\n         row_number() OVER (\n           ORDER BY ts_rank(c.tsv, {OR_QUERY})\n             + (CASE WHEN c.tsv @@ plainto_tsquery('simple', $1) THEN 1 ELSE 0 END) DESC, c.id\n         ) AS r\n  FROM agent_knowledge.chunks c\n  JOIN scoped_docs d ON d.id = c.doc_id\n  WHERE c.tsv @@ {OR_QUERY}\n  ORDER BY r\n  LIMIT {RRF_CANDIDATES}\n), vec AS (\n  SELECT c.id,\n         row_number() OVER (ORDER BY c.embedding <=> ${emb_param}::vector, c.id) AS r\n  FROM agent_knowledge.chunks c\n  JOIN scoped_docs d ON d.id = c.doc_id\n  WHERE c.embedding IS NOT NULL\n  ORDER BY r\n  LIMIT {RRF_CANDIDATES}\n)\nSELECT d.source_path, c.heading_path, c.chunk_text,\n       COALESCE(1.0::float8/({RRF_K}+fts.r), 0)\n         + COALESCE(1.0::float8/({RRF_K}+vec.r), 0) AS rrf_score\nFROM fts\nFULL OUTER JOIN vec ON vec.id = fts.id\nJOIN agent_knowledge.chunks c ON c.id = COALESCE(fts.id, vec.id)\nJOIN scoped_docs d ON d.id = c.doc_id\nORDER BY rrf_score DESC, c.id\nLIMIT {}",
                limit.max(1)
            )
        }
    };
    let like_patterns = scope_like_patterns(source_prefixes);
    // Bind in order: query, [tags], prefixes, like_patterns, [embedding]
    let mut q = sqlx::query(&sql).bind(trimmed);
    if has_tags {
        q = q.bind(tags.to_vec());
    }
    q = q.bind(source_prefixes.to_vec()).bind(like_patterns);
    if let Some(emb) = query_embedding {
        q = q.bind(crate::embed::vector_literal(emb));
    }
    let rows = if query_embedding.is_some() {
        // HNSW query-side tuning (pgvector >= 0.8, verified 0.8.2/0.8.3): with
        // the default iterative_scan=off a filtered HNSW scan stops after
        // ef_search tuples, so the scope-prefix/regex filters could silently
        // empty the vector leg. SET LOCAL scopes the GUCs to this transaction.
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
        .map(|r| SearchHit {
            source_path: r.get("source_path"),
            heading_path: r.get::<Option<String>, _>("heading_path").unwrap_or_default(),
            chunk_text: r.get("chunk_text"),
        })
        .collect())
}

/// Port of context.js sourcePathInScope(scope, sourcePath).
pub fn source_path_in_scope(scope: &Scope, source_path: &str) -> bool {
    let normalized = source_path
        .replace('\\', "/")
        .trim_matches('/')
        .to_lowercase();
    if normalized.is_empty() || normalized.split('/').any(|p| p == "..") {
        return false;
    }
    scope
        .source_prefixes
        .iter()
        .any(|prefix| normalized == *prefix || normalized.starts_with(&format!("{prefix}/")))
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    fn scope(prefixes: &[&str]) -> Scope {
        Scope { project: String::new(), source_prefixes: prefixes.iter().map(|s| s.to_string()).collect(), tags: vec![] }
    }
    #[test]
    fn in_scope_prefix_match() {
        let s = scope(&["my-project"]);
        assert!(super::source_path_in_scope(&s, "My-Project/infra/x.md"));
        assert!(super::source_path_in_scope(&s, "my-project"));
        assert!(!super::source_path_in_scope(&s, "other/x.md"));
        assert!(!super::source_path_in_scope(&s, "my-project/../etc.md"));
    }

    #[test]
    fn escape_like_prefix_escapes_wildcards_and_backslashes() {
        assert_eq!(escape_like_prefix("ops/notes"), "ops/notes/%");
        assert_eq!(escape_like_prefix("a_b%c\\d"), "a\\_b\\%c\\\\d/%");
    }
}
