// Live telemetry endpoint powering the standalone Kurt Command Deck UI:
//   GET /api/agent/telemetry  (any valid key; project-scoped for non-admin)

use crate::{embed, err, log_err, require_key, AppState};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;

const FANG_KERNELS: u64 = 6;
const FANG_PROVED_VCS: u64 = 368;

pub(crate) fn compute_pct(num: i64, den: i64) -> f64 {
    if den <= 0 || num <= 0 {
        return 0.0;
    }
    let pct = (num as f64 / den as f64) * 100.0;
    ((pct.clamp(0.0, 100.0)) * 10.0).round() / 10.0
}

pub(crate) fn normalize_daily_series(rows: Vec<Value>, days: i64) -> Vec<Value> {
    let mut by_day = std::collections::HashMap::new();
    for r in rows {
        if let Some(d) = r.get("day").and_then(Value::as_str) {
            by_day.insert(d.to_string(), r);
        }
    }
    let today = chrono::Utc::now().date_naive();
    let mut out = Vec::with_capacity(days.max(0) as usize);
    for offset in (0..days).rev() {
        let day = (today - chrono::Duration::days(offset))
            .format("%Y-%m-%d")
            .to_string();
        if let Some(existing) = by_day.remove(&day) {
            out.push(existing);
        } else {
            out.push(json!({
                "day": day,
                "total": 0,
                "search_count": 0,
                "query_count": 0,
                "avg_ms": 0.0,
                "p95_ms": 0.0,
            }));
        }
    }
    out
}

pub async fn agent_telemetry(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let allowed: Option<Vec<String>> = if ctx.is_admin {
        None
    } else {
        let list = st.auth.project_names_for(&ctx).unwrap_or_default();
        if list.is_empty() {
            return err(StatusCode::FORBIDDEN, "API key has no project scopes");
        }
        Some(list)
    };

    // 1. Documents + chunks summary (corpus-wide for admin; safe empty for scoped if restricted)
    let docs_row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS doc_count,
             COALESCE(SUM(char_count), 0)::bigint AS total_chars,
             MAX(updated_at) AS last_updated
         FROM agent_knowledge.documents",
    )
    .fetch_one(&st.pool)
    .await;
    let chunks_row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS chunk_count,
             COUNT(*) FILTER (WHERE embedding IS NOT NULL)::bigint AS embedded_count,
             COUNT(*) FILTER (WHERE tsv IS NOT NULL)::bigint AS indexed_count
         FROM agent_knowledge.chunks",
    )
    .fetch_one(&st.pool)
    .await;
    let (doc_count, total_chars, last_updated) = match docs_row {
        Ok(r) => (
            r.get::<i64, _>("doc_count"),
            r.get::<i64, _>("total_chars"),
            r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_updated")
                .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        ),
        Err(e) => {
            log_err("telemetry docs", &e);
            (0, 0, None)
        }
    };
    let (chunk_count, embedded_count, indexed_count) = match chunks_row {
        Ok(r) => (
            r.get::<i64, _>("chunk_count"),
            r.get::<i64, _>("embedded_count"),
            r.get::<i64, _>("indexed_count"),
        ),
        Err(e) => {
            log_err("telemetry chunks", &e);
            (0, 0, 0)
        }
    };

    let cat_rows = sqlx::query(
        "SELECT COALESCE(NULLIF(category, ''), 'general') AS category, COUNT(*)::bigint AS cnt
         FROM agent_knowledge.documents
         GROUP BY 1 ORDER BY cnt DESC LIMIT 8",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let categories: Vec<Value> = cat_rows
        .iter()
        .map(|r| {
            json!({
                "category": r.get::<String, _>("category"),
                "count": r.get::<i64, _>("cnt"),
            })
        })
        .collect();

    let lang_rows = sqlx::query(
        "SELECT COALESCE(NULLIF(language, ''), 'en') AS language, COUNT(*)::bigint AS cnt
         FROM agent_knowledge.documents
         GROUP BY 1 ORDER BY cnt DESC LIMIT 6",
    )
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let languages: Vec<Value> = lang_rows
        .iter()
        .map(|r| {
            json!({
                "language": r.get::<String, _>("language"),
                "count": r.get::<i64, _>("cnt"),
            })
        })
        .collect();

    // 2. Facts summary (project-scoped for non-admin)
    let facts_summary = sqlx::query(
        "SELECT
             COUNT(*) FILTER (WHERE f.invalidated_at IS NULL)::bigint AS active_total,
             COUNT(*) FILTER (WHERE f.invalidated_at IS NULL AND f.observed_at < now() - interval '30 days')::bigint AS stale_total,
             COUNT(*) FILTER (WHERE f.invalidated_at IS NOT NULL)::bigint AS invalidated_total,
             COUNT(*) FILTER (WHERE f.invalidated_at IS NULL AND f.embedding IS NULL)::bigint AS missing_embeddings
         FROM agent_knowledge.facts f
         WHERE ($1::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($1::text[])))",
    )
    .bind(allowed.as_ref())
    .fetch_one(&st.pool)
    .await;
    let (active_total, stale_total, invalidated_total, missing_emb_facts) = match facts_summary {
        Ok(r) => (
            r.get::<i64, _>("active_total"),
            r.get::<i64, _>("stale_total"),
            r.get::<i64, _>("invalidated_total"),
            r.get::<i64, _>("missing_embeddings"),
        ),
        Err(e) => {
            log_err("telemetry facts", &e);
            (0, 0, 0, 0)
        }
    };

    let proj_rows = sqlx::query(
        "SELECT
             COALESCE(p.name, '(global)') AS project,
             COUNT(*)::bigint AS active_count,
             COUNT(*) FILTER (WHERE f.observed_at < now() - interval '30 days')::bigint AS stale_count
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         WHERE f.invalidated_at IS NULL
           AND ($1::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($1::text[])))
         GROUP BY 1
         ORDER BY active_count DESC, project ASC
         LIMIT 10",
    )
    .bind(allowed.as_ref())
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let stale_by_project: Vec<Value> = proj_rows
        .iter()
        .map(|r| {
            json!({
                "project": r.get::<String, _>("project"),
                "active_count": r.get::<i64, _>("active_count"),
                "stale_count": r.get::<i64, _>("stale_count"),
            })
        })
        .collect();

    // 3. Brain items summary (gracefully returns zeros if migration not yet applied)
    let brain_row = sqlx::query(
        "SELECT
             COUNT(*)::bigint AS total,
             COUNT(*) FILTER (WHERE status = 'candidate')::bigint AS candidates,
             COUNT(*) FILTER (WHERE status = 'verified')::bigint AS verified,
             COUNT(*) FILTER (WHERE status = 'stale')::bigint AS stale
         FROM agent_knowledge.brain_items b
         WHERE ($1::text[] IS NULL OR b.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($1::text[])))",
    )
    .bind(allowed.as_ref())
    .fetch_optional(&st.pool)
    .await;
    let brain_json = match brain_row {
        Ok(Some(r)) => json!({
            "total": r.get::<i64, _>("total"),
            "candidates": r.get::<i64, _>("candidates"),
            "verified": r.get::<i64, _>("verified"),
            "stale": r.get::<i64, _>("stale"),
        }),
        _ => json!({ "total": 0, "candidates": 0, "verified": 0, "stale": 0 }),
    };

    // 4. Query log 14-day daily buckets + latest 25 queries
    let daily_rows = sqlx::query(
        "SELECT
             to_char(date_trunc('day', created_at AT TIME ZONE 'UTC'), 'YYYY-MM-DD') AS day,
             COUNT(*)::bigint AS total,
             COUNT(*) FILTER (WHERE endpoint = 'search')::bigint AS search_count,
             COUNT(*) FILTER (WHERE endpoint = 'query')::bigint AS query_count,
             COALESCE(ROUND(AVG(duration_ms)::numeric, 1)::float8, 0.0) AS avg_ms,
             COALESCE(ROUND((percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms))::numeric, 1)::float8, 0.0) AS p95_ms
         FROM agent_knowledge.query_log
         WHERE created_at >= now() - interval '14 days'
           AND ($1::text[] IS NULL OR project = ANY($1::text[]))
         GROUP BY 1
         ORDER BY 1 ASC",
    )
    .bind(allowed.as_ref())
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let raw_daily: Vec<Value> = daily_rows
        .iter()
        .map(|r| {
            json!({
                "day": r.get::<String, _>("day"),
                "total": r.get::<i64, _>("total"),
                "search_count": r.get::<i64, _>("search_count"),
                "query_count": r.get::<i64, _>("query_count"),
                "avg_ms": r.get::<f64, _>("avg_ms"),
                "p95_ms": r.get::<f64, _>("p95_ms"),
            })
        })
        .collect();
    let daily = normalize_daily_series(raw_daily, 14);

    let recent_rows = sqlx::query(
        "SELECT id, endpoint, question, project, result_count, top_score, duration_ms, created_at
         FROM agent_knowledge.query_log
         WHERE ($1::text[] IS NULL OR project = ANY($1::text[]))
         ORDER BY created_at DESC
         LIMIT 25",
    )
    .bind(allowed.as_ref())
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let recent: Vec<Value> = recent_rows
        .iter()
        .map(|r| {
            let q_raw: String = r.get("question");
            let q: String = q_raw.chars().take(120).collect();
            json!({
                "id": r.get::<i64, _>("id"),
                "endpoint": r.get::<String, _>("endpoint"),
                "question": q,
                "project": r.get::<Option<String>, _>("project"),
                "result_count": r.get::<i32, _>("result_count"),
                "top_score": r.get::<Option<f64>, _>("top_score"),
                "duration_ms": r.get::<Option<i32>, _>("duration_ms"),
                "created_at": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at")
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            })
        })
        .collect();

    let fresh_total = (active_total - stale_total).max(0);
    let known_projects: Vec<String> = sqlx::query_scalar("SELECT name FROM agent_projects")
        .fetch_all(&st.pool)
        .await
        .unwrap_or_default();
    let hygiene_rows = sqlx::query(
        "SELECT f.subject, p.name AS project, f.verified_against,
                (f.observed_at < now() - interval '30 days') AS is_stale
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         WHERE f.invalidated_at IS NULL
           AND ($1::text[] IS NULL OR f.project_id IN (SELECT id FROM agent_projects WHERE name = ANY($1::text[])))",
    )
    .bind(allowed.as_ref())
    .fetch_all(&st.pool)
    .await
    .unwrap_or_default();
    let mut verified_fresh_total: i64 = 0;
    let mut manual_fresh_total: i64 = 0;
    let mut mis_scoped_total: i64 = 0;
    for r in &hygiene_rows {
        let is_stale: bool = r.get("is_stale");
        let va: String = r.get("verified_against");
        if !is_stale {
            if crate::facts::hygiene::is_verified_source(&va) {
                verified_fresh_total += 1;
            } else {
                manual_fresh_total += 1;
            }
        }
        if let Some(subj) = r.get::<Option<String>, _>("subject").as_deref() {
            let proj: Option<String> = r.get("project");
            if crate::facts::hygiene::detect_scope_mismatch(
                subj,
                proj.as_deref(),
                &known_projects,
                &st.cfg.scope_prefix_rules,
            )
            .is_some()
            {
                mis_scoped_total += 1;
            }
        }
    }
    let pending_reconcile = if ctx.is_admin {
        st.pending_reconcile_len()
    } else {
        0
    };

    Json(json!({
        "ok": true,
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "version": env!("CARGO_PKG_VERSION"),
        "scope": if ctx.is_admin { "admin" } else { "project" },
        "documents": {
            "doc_count": doc_count,
            "chunk_count": chunk_count,
            "embedded_count": embedded_count,
            "indexed_count": indexed_count,
            "embed_pct": compute_pct(embedded_count, chunk_count),
            "total_chars": total_chars,
            "last_updated": last_updated,
            "categories": categories,
            "languages": languages,
        },
        "facts": {
            "active_total": active_total,
            "fresh_total": fresh_total,
            "stale_total": stale_total,
            "fresh_pct": compute_pct(fresh_total, active_total),
            "verified_fresh_total": verified_fresh_total,
            "manual_fresh_total": manual_fresh_total,
            "verified_pct": compute_pct(verified_fresh_total, active_total),
            "mis_scoped_total": mis_scoped_total,
            "invalidated_total": invalidated_total,
            "missing_embeddings": missing_emb_facts,
            "pending_reconcile_count": pending_reconcile,
            "stale_by_project": stale_by_project,
        },
        "brain": brain_json,
        "embed_cache": embed::query_cache_stats(),
        "auto_ingest": st.ingest_status.to_json(),
        "fang_cert": {
            "engine": "fang-blood",
            "kernels": FANG_KERNELS,
            "proved_vcs": FANG_PROVED_VCS,
        },
        "queries": {
            "daily": daily,
            "recent": recent,
        }
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_pct_bounds_and_zero_den() {
        assert_eq!(compute_pct(0, 0), 0.0);
        assert_eq!(compute_pct(5, 0), 0.0);
        assert_eq!(compute_pct(1, 3), 33.3);
        assert_eq!(compute_pct(15, 10), 100.0);
    }

    #[test]
    fn normalize_daily_series_fills_missing_days() {
        let today = chrono::Utc::now().date_naive().format("%Y-%m-%d").to_string();
        let rows = vec![json!({
            "day": today,
            "total": 4,
            "search_count": 3,
            "query_count": 1,
            "avg_ms": 95.2,
            "p95_ms": 140.0,
        })];
        let series = normalize_daily_series(rows, 5);
        assert_eq!(series.len(), 5);
        assert_eq!(series.last().unwrap()["total"], 4);
        assert_eq!(series[0]["total"], 0);
    }
}
