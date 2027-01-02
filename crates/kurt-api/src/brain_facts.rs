// Unified Brain + Facts recall adapter.
//
// Reads active facts visible to `principal` and maps them to `kurt-brain-core`
// `Candidate` values so Fang-proved scope filtering, status ordering, and
// character budgeting govern both `brain_items` and `facts` in `/brain/recall`.

use crate::{embed, AppState};
use kurt_brain_core::{Candidate, Principal, Scope, Status};
use sqlx::Row;
use uuid::Uuid;

const FACT_RECALL_MAX_DISTANCE: f64 = 0.45;
const STALE_INTERVAL: &str = "30 days";

pub(crate) async fn recall_fact_candidates(
    st: &AppState,
    principal: &Principal,
    allowed_ids: &[Uuid],
    narrowed: Option<&str>,
    query: &str,
    terms: &[String],
    limit: i64,
) -> Vec<Candidate> {
    let query_emb = embed::embed_query(query).await;
    let run = async {
        if let Some(emb) = query_emb.as_deref() {
            let mut tx = st.pool.begin().await?;
            sqlx::query("SET LOCAL hnsw.ef_search = 100")
                .execute(&mut *tx)
                .await?;
            sqlx::query("SET LOCAL hnsw.iterative_scan = 'relaxed_order'")
                .execute(&mut *tx)
                .await?;
            let sql = format!(
                "SELECT f.id, f.statement, f.subject, f.source_path, f.verified_against,
                        f.observed_at, f.observe_count, p.name AS project_name,
                        (f.observed_at < now() - interval '{STALE_INTERVAL}') AS stale
                 FROM agent_knowledge.facts f
                 LEFT JOIN public.agent_projects p ON p.id = f.project_id
                 WHERE f.invalidated_at IS NULL
                   AND f.embedding IS NOT NULL
                   AND (f.embedding <=> $1::vector) < $2
                   AND ($3::boolean OR f.project_id = ANY($4::uuid[]))
                   AND ($5::text IS NULL OR p.name = $5)
                 ORDER BY f.embedding <=> $1::vector
                 LIMIT $6"
            );
            let rows = sqlx::query(&sql)
                .bind(embed::vector_literal(emb))
                .bind(FACT_RECALL_MAX_DISTANCE)
                .bind(principal.admin)
                .bind(allowed_ids)
                .bind(narrowed)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok::<_, sqlx::Error>(rows)
        } else {
            let sql = format!(
                "SELECT f.id, f.statement, f.subject, f.source_path, f.verified_against,
                        f.observed_at, f.observe_count, p.name AS project_name,
                        (f.observed_at < now() - interval '{STALE_INTERVAL}') AS stale
                 FROM agent_knowledge.facts f
                 LEFT JOIN public.agent_projects p ON p.id = f.project_id
                 WHERE f.invalidated_at IS NULL
                   AND ($1::boolean OR f.project_id = ANY($2::uuid[]))
                   AND ($3::text IS NULL OR p.name = $3)
                   AND (cardinality($4::text[]) = 0 OR EXISTS (
                         SELECT 1 FROM unnest($4::text[]) AS term
                         WHERE f.statement ILIKE '%' || term || '%'
                            OR COALESCE(f.subject, '') ILIKE '%' || term || '%'
                   ))
                 ORDER BY f.observed_at DESC
                 LIMIT $5"
            );
            sqlx::query(&sql)
                .bind(principal.admin)
                .bind(allowed_ids)
                .bind(narrowed)
                .bind(terms)
                .bind(limit)
                .fetch_all(&st.pool)
                .await
        }
    };

    let rows = match run.await {
        Ok(r) => r,
        Err(e) => {
            crate::log_err("brain_facts: recall", &e);
            return Vec::new();
        }
    };

    rows.into_iter()
        .map(|row| {
            let id: i64 = row.get("id");
            let statement: String = row.get("statement");
            let subject: Option<String> = row.get("subject");
            let source_path: Option<String> = row.get("source_path");
            let verified_against: String = row.get("verified_against");
            let observed_at: chrono::DateTime<chrono::Utc> = row.get("observed_at");
            let observe_count: i32 = row.get("observe_count");
            let project_name: Option<String> = row.get("project_name");
            let stale: bool = row.get("stale");

            let claim = match subject.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(subj) => format!("[{subj}] {statement}"),
                None => statement,
            };
            Candidate {
                id: format!("fact:{id}"),
                claim,
                status: if stale {
                    Status::Stale
                } else {
                    Status::Verified
                },
                scope: Scope::Project {
                    name: project_name.unwrap_or_else(|| "global".to_string()),
                },
                version: observe_count.max(1) as u32,
                observed_at: observed_at.timestamp(),
                source_ref: source_path.filter(|s| !s.is_empty()).or(Some(verified_against)),
                supersedes_id: None,
            }
        })
        .collect()
}
