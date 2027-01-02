// Orphan document pruning after knowledge ingest.
//
// Deletes indexed rows from `agent_knowledge.documents` (cascading to chunks)
// whose backing Markdown file no longer exists on disk under configured ingest
// roots, protected by a root-existence check, absolute cap, and 25% ratio cap.

use crate::config::IngestRoot;
use sqlx::PgPool;
use std::collections::HashSet;
use std::path::Path;

const DEFAULT_PRUNE_MAX_DOCS: usize = 500;
const RATIO_MIN_ORPHANS: usize = 50;

pub(crate) struct PruneReport {
    pub(crate) orphans_detected: usize,
    pub(crate) pruned: usize,
    pub(crate) skipped_reason: Option<String>,
}

pub(crate) fn prune_max_docs_from_env() -> usize {
    crate::config::env_str("KURT_PRUNE_MAX_DOCS")
        .parse::<usize>()
        .ok()
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_PRUNE_MAX_DOCS)
}

/// Validates whether deleting `orphan_ids` is safe unless `force` is set.
pub(crate) fn evaluate_prune_safety(
    orphan_ids: &[i64],
    total_scoped_docs: usize,
    max_docs: usize,
    force: bool,
) -> Result<Vec<i64>, String> {
    if orphan_ids.is_empty() {
        return Ok(Vec::new());
    }
    if !force {
        if orphan_ids.len() > max_docs {
            return Err(format!(
                "refusing to prune {} orphan docs (exceeds KURT_PRUNE_MAX_DOCS={max_docs}); pass force_prune=true to override",
                orphan_ids.len()
            ));
        }
        if orphan_ids.len() > RATIO_MIN_ORPHANS && orphan_ids.len() * 4 > total_scoped_docs {
            return Err(format!(
                "refusing to prune {} of {} scoped docs (>25% safety cap); pass force_prune=true to override",
                orphan_ids.len(),
                total_scoped_docs
            ));
        }
    }
    Ok(orphan_ids.to_vec())
}

fn path_in_roots(source_path: &str, prefixes: &[String], has_empty_prefix: bool) -> bool {
    if has_empty_prefix {
        return true;
    }
    prefixes
        .iter()
        .any(|p| source_path == p || source_path.starts_with(&format!("{p}/")))
}

/// Detects (and optionally deletes) DB documents missing from `seen_paths`.
pub(crate) async fn prune_orphan_documents(
    pool: &PgPool,
    roots: &[IngestRoot],
    seen_paths: &HashSet<String>,
    dry_run: bool,
    force: bool,
) -> Result<PruneReport, String> {
    if roots.is_empty() {
        return Ok(PruneReport {
            orphans_detected: 0,
            pruned: 0,
            skipped_reason: Some("no ingest roots configured".to_string()),
        });
    }
    for r in roots {
        if !Path::new(&r.root).is_dir() {
            return Ok(PruneReport {
                orphans_detected: 0,
                pruned: 0,
                skipped_reason: Some("ingest root missing on disk".to_string()),
            });
        }
    }

    let has_empty_prefix = roots.iter().any(|r| r.source_prefix.trim().is_empty());
    let prefixes: Vec<String> = roots
        .iter()
        .map(|r| r.source_prefix.trim().trim_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, source_path FROM agent_knowledge.documents")
            .fetch_all(pool)
            .await
            .map_err(|e| {
                crate::log_err("ingest_prune select", &e);
                "failed to load documents for orphan pruning".to_string()
            })?;

    let mut total_scoped = 0usize;
    let mut orphan_ids: Vec<i64> = Vec::new();
    for (id, source_path) in rows {
        if !path_in_roots(&source_path, &prefixes, has_empty_prefix) {
            continue;
        }
        total_scoped += 1;
        if !seen_paths.contains(&source_path) {
            orphan_ids.push(id);
        }
    }

    let detected = orphan_ids.len();
    if detected == 0 {
        return Ok(PruneReport {
            orphans_detected: 0,
            pruned: 0,
            skipped_reason: None,
        });
    }

    let max_docs = prune_max_docs_from_env();
    let approved = match evaluate_prune_safety(&orphan_ids, total_scoped, max_docs, force) {
        Ok(ids) => ids,
        Err(reason) => {
            return Ok(PruneReport {
                orphans_detected: detected,
                pruned: 0,
                skipped_reason: Some(reason),
            });
        }
    };

    if dry_run {
        return Ok(PruneReport {
            orphans_detected: detected,
            pruned: 0,
            skipped_reason: Some("dry_run".to_string()),
        });
    }

    let res = sqlx::query("DELETE FROM agent_knowledge.documents WHERE id = ANY($1::bigint[])")
        .bind(&approved)
        .execute(pool)
        .await
        .map_err(|e| {
            crate::log_err("ingest_prune delete", &e);
            "failed to delete orphan documents".to_string()
        })?;

    Ok(PruneReport {
        orphans_detected: detected,
        pruned: res.rows_affected() as usize,
        skipped_reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_prune_safety_handles_empty_cap_ratio_and_force() {
        assert_eq!(evaluate_prune_safety(&[], 100, 500, false), Ok(vec![]));

        let small: Vec<i64> = (1..=10).collect();
        assert_eq!(evaluate_prune_safety(&small, 20, 500, false), Ok(small));

        let too_many: Vec<i64> = (1..=501).collect();
        assert!(evaluate_prune_safety(&too_many, 5000, 500, false).is_err());
        assert_eq!(
            evaluate_prune_safety(&too_many, 5000, 500, true).unwrap().len(),
            501
        );

        let high_ratio: Vec<i64> = (1..=60).collect();
        assert!(evaluate_prune_safety(&high_ratio, 200, 500, false).is_err());
        assert_eq!(
            evaluate_prune_safety(&high_ratio, 200, 500, true).unwrap().len(),
            60
        );

        assert_eq!(
            evaluate_prune_safety(&high_ratio, 300, 500, false).unwrap().len(),
            60
        );
    }

    #[test]
    fn path_in_roots_respects_prefix_boundaries() {
        let prefixes = vec!["docs".to_string(), "ops/notes".to_string()];
        assert!(path_in_roots("docs/a.md", &prefixes, false));
        assert!(path_in_roots("ops/notes/runbook.md", &prefixes, false));
        assert!(!path_in_roots("docs2/a.md", &prefixes, false));
        assert!(path_in_roots("anything/x.md", &prefixes, true));
    }
}
