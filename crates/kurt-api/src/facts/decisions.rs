// POST /api/agent/decisions — compact task decision brief with source, date,
// lineage version, and directly superseded decision references.

use super::*;

const DEFAULT_DECISIONS_LIMIT: i64 = 8;
const MAX_DECISIONS_LIMIT: i64 = 25;
const MAX_TOPIC_TOKENS: usize = 8;

/// Extracts normalized lowercase search tokens from a topic string.
pub(crate) fn extract_topic_tokens(topic: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in topic.split(|c: char| !c.is_alphanumeric()) {
        let tok = raw.trim().to_lowercase();
        if tok.chars().count() >= 2 && !out.contains(&tok) {
            out.push(tok);
            if out.len() >= MAX_TOPIC_TOKENS {
                break;
            }
        }
    }
    out
}

/// Renders a compact markdown brief suitable for injecting into a task prompt.
pub(crate) fn format_decision_brief(
    topic: Option<&str>,
    project: Option<&str>,
    decisions: &[Value],
) -> String {
    let mut title = String::from("# Decision Brief");
    if let Some(t) = topic.map(str::trim).filter(|t| !t.is_empty()) {
        title.push_str(&format!(" — {t}"));
    }
    if let Some(p) = project.map(str::trim).filter(|p| !p.is_empty()) {
        title.push_str(&format!(" ({p})"));
    }
    let mut lines = vec![title];
    if decisions.is_empty() {
        lines.push(String::new());
        lines.push("No matching decisions found.".to_string());
        return lines.join("\n");
    }
    lines.push(String::new());
    for d in decisions {
        let id = d.get("id").and_then(Value::as_i64).unwrap_or(0);
        let subj = d
            .get("subject")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| format!("`{s}`"))
            .unwrap_or_else(|| format!("#{id}"));
        let ver = d.get("version").and_then(Value::as_i64).unwrap_or(1);
        let date = d
            .get("observed_at")
            .and_then(Value::as_str)
            .map(|s| s.chars().take(10).collect::<String>())
            .unwrap_or_else(|| "unknown".to_string());
        let stale_tag = if d.get("stale").and_then(Value::as_bool).unwrap_or(false) {
            " [stale]"
        } else {
            ""
        };
        let stmt = d.get("statement").and_then(Value::as_str).unwrap_or("");
        let source = d
            .get("source_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| d.get("verified_against").and_then(Value::as_str))
            .unwrap_or("manual");
        let mut bullet = format!("- {subj} (v{ver}, {date}){stale_tag}: {stmt} [source: {source}]");
        if let Some(prev) = d.get("supersedes").and_then(Value::as_array) {
            if !prev.is_empty() {
                let refs: Vec<String> = prev
                    .iter()
                    .take(3)
                    .filter_map(|p| {
                        let pid = p.get("id").and_then(Value::as_i64)?;
                        let pdate = p
                            .get("observed_at")
                            .and_then(Value::as_str)
                            .map(|s| s.chars().take(10).collect::<String>())
                            .unwrap_or_default();
                        if pdate.is_empty() {
                            Some(format!("#{pid}"))
                        } else {
                            Some(format!("#{pid} ({pdate})"))
                        }
                    })
                    .collect();
                if !refs.is_empty() {
                    bullet.push_str(&format!(" [replaces: {}]", refs.join(", ")));
                }
            }
        }
        lines.push(bullet);
    }
    lines.join("\n")
}

pub async fn agent_decisions(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    let ctx = match require_key(&st, &headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let topic = body
        .get("topic")
        .or_else(|| body.get("query"))
        .or_else(|| body.get("subject"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let include_superseded = body
        .get("include_superseded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = body
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_DECISIONS_LIMIT)
        .clamp(1, MAX_DECISIONS_LIMIT);

    let (project_id, project_name): (Option<uuid::Uuid>, Option<String>) =
        match body.get("project").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => {
                let canonical = canonical_project_name(&st.cfg, p);
                if !st.auth.can_access_project(&st.cfg, &ctx, &canonical) {
                    return err(StatusCode::FORBIDDEN, "API key is not authorized for this project");
                }
                let row = sqlx::query(
                    "SELECT id, name FROM agent_projects
                     WHERE name = $1 OR lower(name) = lower($1)
                     ORDER BY (name = $1) DESC LIMIT 1",
                )
                .bind(&canonical)
                .fetch_optional(&st.pool)
                .await;
                match row {
                    Ok(Some(r)) => (Some(r.get("id")), Some(r.get("name"))),
                    Ok(None) => return bad("project is not registered"),
                    Err(e) => {
                        log_err("decisions project lookup", &e);
                        return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
                    }
                }
            }
            _ => (None, None),
        };

    let query_emb = match &topic {
        Some(t) => embed::embed_query(t).await,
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

    if !include_superseded {
        conds.push("f.invalidated_at IS NULL".to_string());
    }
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

    let order = match (&topic, &query_emb) {
        (Some(_), Some(emb)) => {
            let p = ph(&mut binds, &mut idx, Bind::Text(embed::vector_literal(emb)));
            format!("f.embedding <=> {p}::vector NULLS LAST, f.observed_at DESC")
        }
        (Some(t), None) => {
            let full_p = ph(&mut binds, &mut idx, Bind::Text(t.clone()));
            let tokens = extract_topic_tokens(t);
            if !tokens.is_empty() {
                let mut ors = Vec::new();
                for tok in tokens {
                    let tp = ph(&mut binds, &mut idx, Bind::Text(tok));
                    ors.push(format!(
                        "(f.subject ILIKE '%' || {tp} || '%' \
                          OR f.statement ILIKE '%' || {tp} || '%' \
                          OR COALESCE(f.source_path, '') ILIKE '%' || {tp} || '%')"
                    ));
                }
                conds.push(format!("({})", ors.join(" OR ")));
            }
            format!(
                "(CASE WHEN f.statement ILIKE '%' || {full_p} || '%' \
                            OR COALESCE(f.subject, '') ILIKE '%' || {full_p} || '%' \
                       THEN 0 ELSE 1 END), f.observed_at DESC"
            )
        }
        _ => "f.observed_at DESC".to_string(),
    };

    let where_clause = if conds.is_empty() {
        "TRUE".to_string()
    } else {
        conds.join("\n  AND ")
    };

    let sql = format!(
        "WITH RECURSIVE lineage AS (
             SELECT id AS ancestor_id, superseded_by AS cur_id, 1 AS depth
             FROM agent_knowledge.facts
             WHERE superseded_by IS NOT NULL
             UNION ALL
             SELECT l.ancestor_id, f.superseded_by, l.depth + 1
             FROM lineage l
             JOIN agent_knowledge.facts f ON f.id = l.cur_id
             WHERE f.superseded_by IS NOT NULL AND l.depth < 32
         ),
         depths AS (
             SELECT cur_id AS fact_id, MAX(depth) + 1 AS version
             FROM lineage
             GROUP BY cur_id
         )
         SELECT f.id, f.statement, f.subject, p.name AS project, f.source_path,
                f.observed_at, f.valid_from, f.invalidated_at, f.superseded_by,
                f.verified_against, f.confidence, f.observe_count, f.created_by,
                (f.invalidated_at IS NULL AND f.observed_at < now() - interval '{STALE_INTERVAL}') AS stale,
                COALESCE(d.version, 1)::bigint AS version,
                COALESCE((
                    SELECT jsonb_agg(sub ORDER BY sub.observed_at DESC)
                    FROM (
                        SELECT prev.id, prev.statement, prev.observed_at, prev.invalidated_at
                        FROM agent_knowledge.facts prev
                        WHERE prev.superseded_by = f.id
                        ORDER BY prev.observed_at DESC
                        LIMIT 5
                    ) sub
                ), '[]'::jsonb) AS supersedes,
                (SELECT COUNT(*)::bigint FROM agent_knowledge.facts prev WHERE prev.superseded_by = f.id) AS supersedes_count
         FROM agent_knowledge.facts f
         LEFT JOIN agent_projects p ON p.id = f.project_id
         LEFT JOIN depths d ON d.fact_id = f.id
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
            log_err("decisions query", &e);
            return err(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };

    let ts = |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut stale_count = 0usize;
    let decisions: Vec<Value> = rows
        .iter()
        .map(|r| {
            let stale = r.get::<bool, _>("stale");
            if stale {
                stale_count += 1;
            }
            json!({
                "id": r.get::<i64, _>("id"),
                "subject": r.get::<Option<String>, _>("subject"),
                "statement": r.get::<String, _>("statement"),
                "project": r.get::<Option<String>, _>("project"),
                "source_path": r.get::<Option<String>, _>("source_path"),
                "verified_against": r.get::<String, _>("verified_against"),
                "observed_at": ts(r.get("observed_at")),
                "valid_from": ts(r.get("valid_from")),
                "invalidated_at": r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("invalidated_at").map(ts),
                "superseded_by": r.get::<Option<i64>, _>("superseded_by"),
                "observe_count": r.get::<i32, _>("observe_count"),
                "created_by": r.get::<String, _>("created_by"),
                "confidence": r.get::<Option<f32>, _>("confidence"),
                "stale": stale,
                "version": r.get::<i64, _>("version"),
                "supersedes": r.get::<Value, _>("supersedes"),
                "supersedes_count": r.get::<i64, _>("supersedes_count"),
            })
        })
        .collect();
    let brief_markdown = format_decision_brief(topic.as_deref(), project_name.as_deref(), &decisions);
    Json(json!({
        "topic": topic,
        "project": project_name,
        "count": decisions.len(),
        "stale_count": stale_count,
        "decisions": decisions,
        "brief_markdown": brief_markdown,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_topic_tokens_normalizes_and_dedups() {
        assert_eq!(
            extract_topic_tokens("Print: color & files! print/STL"),
            vec!["print", "color", "files", "stl"]
        );
        assert_eq!(extract_topic_tokens("a / b"), Vec::<String>::new());
        assert_eq!(
            extract_topic_tokens("one two three four five six seven eight nine ten").len(),
            MAX_TOPIC_TOKENS
        );
    }

    #[test]
    fn format_decision_brief_renders_version_source_date_stale_and_replaces() {
        let items = vec![
            json!({
                "id": 12,
                "subject": "print/colors",
                "statement": "Use matte PLA profile with calibrated sRGB palette.",
                "source_path": "docs/print.md",
                "verified_against": "file:docs/print.md",
                "observed_at": "2026-12-28T10:00:00.000Z",
                "version": 2,
                "stale": false,
                "supersedes": [{"id": 5, "observed_at": "2026-11-01T08:00:00.000Z"}],
            }),
            json!({
                "id": 15,
                "subject": "ui/devices",
                "statement": "Support desktop and mobile Safari.",
                "source_path": null,
                "verified_against": "manual",
                "observed_at": "2026-10-01T08:00:00.000Z",
                "version": 1,
                "stale": true,
                "supersedes": [],
            }),
        ];
        let md = format_decision_brief(Some("print"), Some("Configurator"), &items);
        assert!(md.starts_with("# Decision Brief — print (Configurator)"));
        assert!(md.contains("`print/colors` (v2, 2026-12-28):"));
        assert!(md.contains("[source: docs/print.md]"));
        assert!(md.contains("[replaces: #5 (2026-11-01)]"));
        assert!(md.contains("`ui/devices` (v1, 2026-10-01) [stale]:"));
        assert!(md.contains("[source: manual]"));
    }

    #[test]
    fn format_decision_brief_handles_empty_list() {
        let md = format_decision_brief(Some("unknown"), None, &[]);
        assert!(md.contains("No matching decisions found."));
    }
}
