// Fase 4 (feature 3) — deterministisk kurator: POST /api/agent/curate (admin).
//
// 5 deterministiske checks (ingen LLM-kald — kun SQL, fs-exists og ÉT
// `docker ps -a`):
//   a) stale_facts        — aktive facts der ikke er re-verificeret i >30 dage
//                           (samme interval som facts.rs' STALE-markering).
//   b) missing_sources    — agent_knowledge.documents hvis kildefil ikke
//                           længere findes på disken (source_path mappes til
//                           fs-sti via cfg.ingest_roots' source_prefix).
//   c) embedding_backlog  — chunks + aktive facts med embedding IS NULL
//                           (materiale til embed-backfill).
//   d) containers         — containere der IKKE kører (exited/dead/created);
//                           leftover exited containers spam alert tickets
//                           (kendt gotcha). Ét `docker ps -a` via
//                           std::process::Command i spawn_blocking.
//   e) query_log          — retention: sletter agent_knowledge.query_log-rækker
//                           ældre end 90 dage og rapporterer deleted/retained.
//
// Hvert check er best-effort: en fejl lander som {"error": ...} i det checks
// JSON-felt og fælder ikke de øvrige checks eller requesten (samme filosofi som
// facts-journalen). Svaret er altid 200 med counts pr. check.
//
// Rapportnote: knowledge/kurt/curator/YYYY-MM-DD.md under write root — én note
// pr. dag, OVERSKRIVES ved hver kørsel samme dag (ikke append), skrevet via
// atomic_write + ingest_document (samme mønster som facts-journalen) så
// rapporten er søgbar gennem Kurt.

use axum::{
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::config::IngestRoot;
use crate::{atomic_write, ingest, log_err, require_admin, AppState};

/// Matcher facts.rs' STALE_INTERVAL (30 dage uden re-verifikation = stale).
const FACT_STALE_INTERVAL: &str = "30 days";
/// Query-log-retention: rækker ældre end dette slettes af check (e).
const QUERY_LOG_RETENTION_DAYS: i32 = 90;
/// Max antal eksempler pr. check i JSON-svar og rapportnote.
const SAMPLE_LIMIT: usize = 10;

// Serialiserer rapport-skrivningen (read-check-write af dagens fil), samme idé
// som JOURNAL_LOCK i facts.rs.
static CURATOR_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn err_value(context: &str, e: &dyn std::fmt::Display) -> Value {
    log_err(context, e);
    json!({ "error": e.to_string() })
}

// ---- check a: stale facts ---------------------------------------------------

async fn check_stale_facts(st: &AppState) -> Value {
    let count: i64 = match sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM agent_knowledge.facts
         WHERE invalidated_at IS NULL
           AND observed_at < now() - interval '{FACT_STALE_INTERVAL}'"
    ))
    .fetch_one(&st.pool)
    .await
    {
        Ok(c) => c,
        Err(e) => return err_value("curate stale_facts count", &e),
    };
    let sample = match sqlx::query(&format!(
        "SELECT id, subject, statement, verified_against,
                (now()::date - observed_at::date) AS days_old
         FROM agent_knowledge.facts
         WHERE invalidated_at IS NULL
           AND observed_at < now() - interval '{FACT_STALE_INTERVAL}'
         ORDER BY observed_at ASC
         LIMIT {SAMPLE_LIMIT}"
    ))
    .fetch_all(&st.pool)
    .await
    {
        Ok(rows) => rows
            .iter()
            .map(|r| {
                let statement: String = r.get("statement");
                json!({
                    "id": r.get::<i64, _>("id"),
                    "subject": r.get::<Option<String>, _>("subject"),
                    "statement": statement.chars().take(160).collect::<String>(),
                    "verified_against": r.get::<String, _>("verified_against"),
                    "days_old": r.get::<i32, _>("days_old"),
                })
            })
            .collect::<Vec<_>>(),
        Err(e) => return err_value("curate stale_facts sample", &e),
    };
    json!({ "stale_interval": FACT_STALE_INTERVAL, "count": count, "sample": sample })
}

// ---- check b: documents whose source file is gone ---------------------------

/// Mapper et dokument-source_path tilbage til dets filsystem-sti via
/// ingest-roots (invers af run_knowledge_ingest's præfiksering). None når
/// stien ikke kan mappes (intet præfiks matcher og ingen rod uden præfiks).
fn fs_path_for_source(roots: &[IngestRoot], source_path: &str) -> Option<String> {
    for r in roots {
        if r.source_prefix.is_empty() {
            continue;
        }
        if let Some(rest) = source_path.strip_prefix(&format!("{}/", r.source_prefix)) {
            return Some(format!("{}/{}", r.root.trim_end_matches('/'), rest));
        }
    }
    roots
        .iter()
        .find(|r| r.source_prefix.is_empty())
        .map(|r| format!("{}/{}", r.root.trim_end_matches('/'), source_path))
}

async fn check_missing_sources(st: &AppState) -> Value {
    let paths: Vec<String> = match sqlx::query_scalar(
        "SELECT source_path FROM agent_knowledge.documents ORDER BY source_path",
    )
    .fetch_all(&st.pool)
    .await
    {
        Ok(p) => p,
        Err(e) => return err_value("curate missing_sources query", &e),
    };
    let roots = st.cfg.ingest_roots.clone();
    // fs-exists over (potentielt tusindvis af) stier: blokerende fs-kald samlet
    // i én spawn_blocking, ikke på async-runtimen.
    let res = tokio::task::spawn_blocking(move || {
        let mut missing: Vec<String> = Vec::new();
        let mut unmapped: i64 = 0;
        for sp in &paths {
            match fs_path_for_source(&roots, sp) {
                Some(fs) => {
                    if !std::path::Path::new(&fs).exists() {
                        missing.push(sp.clone());
                    }
                }
                None => unmapped += 1,
            }
        }
        (paths.len() as i64, missing, unmapped)
    })
    .await;
    match res {
        Ok((checked, missing, unmapped)) => json!({
            "checked": checked,
            "count": missing.len(),
            "unmapped": unmapped,
            "sample": missing.iter().take(SAMPLE_LIMIT).collect::<Vec<_>>(),
        }),
        Err(e) => err_value("curate missing_sources join", &e),
    }
}

// ---- check c: embedding backlog ---------------------------------------------

async fn check_embedding_backlog(st: &AppState) -> Value {
    match sqlx::query(
        "SELECT
           (SELECT COUNT(*) FROM agent_knowledge.chunks WHERE embedding IS NULL) AS chunks_missing,
           (SELECT COUNT(*) FROM agent_knowledge.facts
             WHERE invalidated_at IS NULL AND embedding IS NULL) AS facts_missing",
    )
    .fetch_one(&st.pool)
    .await
    {
        Ok(r) => json!({
            "chunks_missing": r.get::<i64, _>("chunks_missing"),
            "facts_missing": r.get::<i64, _>("facts_missing"),
        }),
        Err(e) => err_value("curate embedding_backlog", &e),
    }
}

// ---- check d: containers not running ----------------------------------------

/// Parser `docker ps -a --format '{{.Names}}\t{{.State}}\t{{.Status}}'`-output
/// til (name, state, status)-tripler. Rækker uden 3 felter springes over.
fn parse_docker_ps(output: &str) -> Vec<(String, String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let mut it = line.splitn(3, '\t');
            match (it.next(), it.next(), it.next()) {
                (Some(n), Some(st), Some(status)) if !n.is_empty() => {
                    Some((n.to_string(), st.to_string(), status.to_string()))
                }
                _ => None,
            }
        })
        .collect()
}

/// Hard timeout paa docker-kaldet: en haengende docker.sock maa ikke haenge
/// requesten (og dermed CURATOR_LOCK) for evigt.
const DOCKER_TIMEOUT_SECS: u64 = 30;

async fn check_containers() -> Value {
    // ÉT docker ps -a. Containeren har docker-CLI + docker.sock mountet.
    // tokio::process + kill_on_drop: ved timeout droppes futuren og barnet
    // SIGKILL'es — ingen efterladt proces, ingen laekket blocking-traad.
    let mut cmd = tokio::process::Command::new("docker");
    cmd.args(["ps", "-a", "--format", "{{.Names}}\t{{.State}}\t{{.Status}}"])
        .kill_on_drop(true);
    let out = match tokio::time::timeout(std::time::Duration::from_secs(DOCKER_TIMEOUT_SECS), cmd.output()).await {
        Err(_) => return err_value("curate containers", &format!("docker ps -a timed out after {DOCKER_TIMEOUT_SECS}s")),
        Ok(Err(e)) => return err_value("curate containers exec", &e),
        Ok(Ok(o)) => o,
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return err_value("curate containers", &format!("docker ps -a failed: {stderr}"));
    }
    let rows = parse_docker_ps(&String::from_utf8_lossy(&out.stdout));
    let not_running: Vec<&(String, String, String)> =
        rows.iter().filter(|(_, state, _)| state != "running").collect();
    json!({
        "total": rows.len(),
        "count": not_running.len(),
        "sample": not_running
            .iter()
            .take(SAMPLE_LIMIT)
            .map(|(n, st, status)| json!({ "name": n, "state": st, "status": status }))
            .collect::<Vec<_>>(),
    })
}

// ---- check e: query-log retention -------------------------------------------

async fn check_query_log_retention(st: &AppState) -> Value {
    let deleted = match sqlx::query(
        "DELETE FROM agent_knowledge.query_log
         WHERE created_at < now() - make_interval(days => $1)",
    )
    .bind(QUERY_LOG_RETENTION_DAYS)
    .execute(&st.pool)
    .await
    {
        Ok(r) => r.rows_affected() as i64,
        Err(e) => return err_value("curate query_log delete", &e),
    };
    let retained: i64 = match sqlx::query_scalar("SELECT COUNT(*) FROM agent_knowledge.query_log")
        .fetch_one(&st.pool)
        .await
    {
        Ok(c) => c,
        Err(e) => return err_value("curate query_log count", &e),
    };
    json!({ "retention_days": QUERY_LOG_RETENTION_DAYS, "deleted": deleted, "retained": retained })
}

// ---- rapportnote ------------------------------------------------------------

fn sample_lines(check: &Value, f: impl Fn(&Value) -> String) -> String {
    check
        .get("sample")
        .and_then(|s| s.as_array())
        .map(|arr| arr.iter().map(|v| format!("- {}\n", f(v))).collect::<String>())
        .unwrap_or_default()
}

fn count_or_error(check: &Value) -> String {
    match check.get("error").and_then(|e| e.as_str()) {
        Some(e) => format!("CHECK FAILED: {e}"),
        None => check.get("count").and_then(|c| c.as_i64()).map(|c| c.to_string()).unwrap_or_default(),
    }
}

/// Ren rendering af dagens rapport (testbar uden DB/docker).
fn render_report(date: &str, ran_at: &str, checks: &Value) -> String {
    let a = &checks["stale_facts"];
    let b = &checks["missing_sources"];
    let c = &checks["embedding_backlog"];
    let d = &checks["containers"];
    let e = &checks["query_log"];
    let mut out = format!(
        "# Kurt curator report — {date}\n\n\
         Daily deterministic curator run (POST /api/agent/curate). This note is\n\
         overwritten on every run of the day; the endpoint's JSON response carries the\n\
         same counts. Numbers reflect the live DB/filesystem/docker state at run time.\n\n\
         Generated: {ran_at}\n\n"
    );
    out.push_str(&format!(
        "## a) Stale facts (active, unverified for >{FACT_STALE_INTERVAL})\n\nCount: {}\n\n",
        count_or_error(a)
    ));
    out.push_str(&sample_lines(a, |v| {
        format!(
            "fact #{} [{}] {} (last verified {}d ago against {})",
            v["id"],
            v["subject"].as_str().unwrap_or("-"),
            v["statement"].as_str().unwrap_or(""),
            v["days_old"],
            v["verified_against"].as_str().unwrap_or("?"),
        )
    }));
    out.push_str(&format!(
        "\n## b) Documents whose source file is missing on disk\n\nChecked: {} — missing: {} — unmapped: {}\n\n",
        b.get("checked").and_then(|v| v.as_i64()).unwrap_or(0),
        count_or_error(b),
        b.get("unmapped").and_then(|v| v.as_i64()).unwrap_or(0),
    ));
    out.push_str(&sample_lines(b, |v| v.as_str().unwrap_or("").to_string()));
    out.push_str(&format!(
        "\n## c) Embedding backlog\n\nChunks missing embedding: {}\nActive facts missing embedding: {}\n",
        c.get("chunks_missing").map(|v| v.to_string()).unwrap_or_else(|| count_or_error(c)),
        c.get("facts_missing").map(|v| v.to_string()).unwrap_or_else(|| count_or_error(c)),
    ));
    out.push_str(&format!(
        "\n## d) Containers not running\n\nTotal: {} — not running: {}\n\n",
        d.get("total").and_then(|v| v.as_i64()).unwrap_or(0),
        count_or_error(d),
    ));
    out.push_str(&sample_lines(d, |v| {
        format!(
            "{} ({} — {})",
            v["name"].as_str().unwrap_or("?"),
            v["state"].as_str().unwrap_or("?"),
            v["status"].as_str().unwrap_or("?"),
        )
    }));
    out.push_str(&format!(
        "\n## e) Query-log retention ({} days)\n\nDeleted: {} — retained: {}\n",
        e.get("retention_days").and_then(|v| v.as_i64()).unwrap_or(QUERY_LOG_RETENTION_DAYS as i64),
        e.get("deleted").map(|v| v.to_string()).unwrap_or_else(|| count_or_error(e)),
        e.get("retained").and_then(|v| v.as_i64()).unwrap_or(0),
    ));
    out
}

/// Skriver + ingester dagens rapportnote. Best-effort: fejl logges og
/// rapporteres i "report"-feltet, fælder aldrig requesten.
async fn write_report(st: &AppState, ran_at: chrono::DateTime<chrono::Utc>, checks: &Value) -> Value {
    let date = ran_at.format("%Y-%m-%d").to_string();
    // Første segment "knowledge" er en safe slug under write root — samme
    // layoutkontrakt som kurt_write / facts-journalen.
    let rel = format!("knowledge/kurt/curator/{date}.md");
    let content = render_report(&date, &ran_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true), checks);
    let root = std::path::Path::new(&st.cfg.write_root);
    let path = root.join(&rel);
    if let Err(e) = atomic_write(&path, root, &content) {
        log_err("curate report write", &e);
        return json!({ "path": rel, "written": false, "error": e });
    }
    let doc = match ingest::document_for_content(&rel, &content) {
        Some(d) => d,
        None => return json!({ "path": rel, "written": true, "indexed": false }),
    };
    match ingest::ingest_document(&st.pool, &doc).await {
        Ok(r) => json!({ "path": rel, "written": true, "indexed": true, "indexed_chunks": r.indexed }),
        Err(e) => {
            log_err("curate report ingest", &e);
            json!({ "path": rel, "written": true, "indexed": false, "error": e })
        }
    }
}

// ---- POST /api/agent/curate -------------------------------------------------

pub async fn agent_curate(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_admin(&st, &headers) {
        return r;
    }
    let _guard = CURATOR_LOCK.lock().await;
    let ran_at = chrono::Utc::now();
    let checks = json!({
        "stale_facts": check_stale_facts(&st).await,
        "missing_sources": check_missing_sources(&st).await,
        "embedding_backlog": check_embedding_backlog(&st).await,
        "containers": check_containers().await,
        "query_log": check_query_log_retention(&st).await,
    });
    let report = write_report(&st, ran_at, &checks).await;
    Json(json!({
        "ok": true,
        "ran_at": ran_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "checks": checks,
        "report": report,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Vec<IngestRoot> {
        vec![
            IngestRoot { root: "/srv/knowledge".into(), source_prefix: "".into() },
            IngestRoot { root: "/srv/app-a".into(), source_prefix: "app-a".into() },
            IngestRoot { root: "/srv/notes/".into(), source_prefix: "notes".into() },
        ]
    }

    #[test]
    fn fs_path_prefix_mapping() {
        let r = roots();
        assert_eq!(
            fs_path_for_source(&r, "app-a/docs/PLAN.md").as_deref(),
            Some("/srv/app-a/docs/PLAN.md")
        );
        assert_eq!(
            fs_path_for_source(&r, "notes/x.md").as_deref(),
            Some("/srv/notes/x.md")
        );
        // ingen præfiks-match -> roden uden præfiks
        assert_eq!(
            fs_path_for_source(&r, "knowledge/kurt/curator/2026-08-30.md").as_deref(),
            Some("/srv/knowledge/knowledge/kurt/curator/2026-08-30.md")
        );
        // "notesx/..." must NOT match the notes prefix
        assert_eq!(
            fs_path_for_source(&r, "notesx/x.md").as_deref(),
            Some("/srv/knowledge/notesx/x.md")
        );
    }

    #[test]
    fn fs_path_unmappable_without_bare_root() {
        let r = vec![IngestRoot { root: "/srv/app-a".into(), source_prefix: "app-a".into() }];
        assert_eq!(fs_path_for_source(&r, "other/x.md"), None);
    }

    #[test]
    fn docker_ps_parse() {
        let out = "kurt_rust_stage\trunning\tUp 3 days\nold_job\texited\tExited (0) 2 weeks ago\nbroken-line\n";
        let rows = parse_docker_ps(out);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "kurt_rust_stage");
        assert_eq!(rows[1], ("old_job".into(), "exited".into(), "Exited (0) 2 weeks ago".into()));
    }

    #[test]
    fn report_renders_counts_and_samples() {
        let checks = json!({
            "stale_facts": { "count": 1, "sample": [
                { "id": 7, "subject": "app-01", "statement": "s", "verified_against": "manual", "days_old": 42 }
            ]},
            "missing_sources": { "checked": 100, "count": 2, "unmapped": 0, "sample": ["a.md", "b.md"] },
            "embedding_backlog": { "chunks_missing": 3, "facts_missing": 0 },
            "containers": { "total": 10, "count": 1, "sample": [
                { "name": "old_job", "state": "exited", "status": "Exited (0) 2 weeks ago" }
            ]},
            "query_log": { "retention_days": 90, "deleted": 5, "retained": 1000 },
        });
        let md = render_report("2026-08-30", "2026-08-30T04:00:00Z", &checks);
        assert!(md.contains("# Kurt curator report — 2026-08-30"));
        assert!(md.contains("fact #7 [app-01] s (last verified 42d ago against manual)"));
        assert!(md.contains("- a.md"));
        assert!(md.contains("Chunks missing embedding: 3"));
        assert!(md.contains("old_job (exited — Exited (0) 2 weeks ago)"));
        assert!(md.contains("Deleted: 5 — retained: 1000"));
    }

    #[test]
    fn report_renders_check_error() {
        let checks = json!({
            "stale_facts": { "error": "database error" },
            "missing_sources": {}, "embedding_backlog": {}, "containers": {}, "query_log": {},
        });
        let md = render_report("2026-08-30", "2026-08-30T04:00:00Z", &checks);
        assert!(md.contains("CHECK FAILED: database error"));
    }
}
