// Port of deployed api/knowledge/live-data.js — live read-only DB lookups that
// augment /api/agent/query. Connections use the shared mcp_ro role and talk to
// Postgres directly with default_transaction_read_only=on + a statement timeout.
// EVERY statement passes the ported guard (live_guard::validate_live_sql) — a bug
// here is a data-exfil/mutation risk, so the guard gates all execution and the
// source list + connection strings are config/env-driven (no hardcoding).
use crate::config::env_str;
use crate::live_guard::{ensure_row_limit, validate_live_sql};
use crate::{call_deepseek, pg_row_to_json, AppState};
use serde_json::{json, Value};
use sqlx::{postgres::PgPoolOptions, Column, PgPool, Row};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_QUERIES_PER_QUESTION: usize = 2;
const MAX_ROWS_TO_MODEL: usize = 50;
const DEFAULT_ROW_LIMIT: u32 = 200;
const MAX_CELL_CHARS: usize = 300;
const STATEMENT_TIMEOUT_MS: u64 = 5000;
const TABLE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug)]
pub struct SourceDef {
    pub name: String,
    pub env_var: String,
    pub project: Option<String>,
    pub admin_only: bool,
    pub description: String,
}

static LIVE_SOURCES_CACHE: Mutex<Option<(String, Vec<SourceDef>)>> = Mutex::new(None);

/// Loads live read-only DB source metadata from `KURT_LIVE_SOURCES` JSON array:
/// `[{"name":"app-prod","env_var":"KURT_LIVE_DB_APP_PROD","project":"my-app","admin_only":false,"description":"..."}]`
/// Cached by raw env value so normal requests avoid re-parsing JSON while env changes still take effect.
fn source_defs() -> Vec<SourceDef> {
    let raw = env_str("KURT_LIVE_SOURCES");
    let mut guard = LIVE_SOURCES_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_raw, cached_defs)) = guard.as_ref() {
        if *cached_raw == raw {
            return cached_defs.clone();
        }
    }
    let defs: Vec<SourceDef> = if raw.is_empty() {
        Vec::new()
    } else if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw) {
        items
            .into_iter()
            .filter_map(|it| {
                let name = it.get("name")?.as_str()?.trim().to_string();
                let env_var = it.get("env_var")?.as_str()?.trim().to_string();
                if name.is_empty() || env_var.is_empty() {
                    return None;
                }
                let project = it
                    .get("project")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let admin_only = it.get("admin_only").and_then(Value::as_bool).unwrap_or(false);
                let description = it
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                Some(SourceDef { name, env_var, project, admin_only, description })
            })
            .collect()
    } else {
        Vec::new()
    };
    *guard = Some((raw, defs.clone()));
    defs
}

fn source_by_name(name: &str) -> Option<SourceDef> {
    source_defs().into_iter().find(|d| d.name == name)
}

pub fn is_enabled() -> bool {
    env_str("KURT_LIVE_DATA") == "1" && !configured_sources().is_empty()
}

pub fn configured_sources() -> Vec<SourceDef> {
    source_defs().into_iter().filter(|d| !env_str(&d.env_var).is_empty()).collect()
}

/// Sources this request may query: adminOnly -> admin key; else project-scoped.
pub fn sources_for_request<F: Fn(&str) -> bool>(is_admin: bool, can_access: F) -> Vec<SourceDef> {
    configured_sources()
        .into_iter()
        .filter(|d| if d.admin_only { is_admin } else { d.project.as_deref().map(&can_access).unwrap_or(false) })
        .collect()
}

type TableCache = HashMap<String, (Instant, Vec<String>)>;

// lazy read-only pools + table catalog cache
static POOLS: Mutex<Option<HashMap<String, PgPool>>> = Mutex::new(None);
static TABLE_CACHE: Mutex<Option<TableCache>> = Mutex::new(None);

async fn pool_for(name: &str) -> Result<PgPool, String> {
    {
        let guard = POOLS.lock().unwrap();
        if let Some(m) = guard.as_ref() {
            if let Some(p) = m.get(name) {
                return Ok(p.clone());
            }
        }
    }
    let def = source_by_name(name).ok_or_else(|| format!("unknown live source: {name}"))?;
    let conn = env_str(&def.env_var);
    if conn.is_empty() {
        return Err(format!("unknown live source: {name}"));
    }
    let opts: sqlx::postgres::PgConnectOptions = conn
        .parse::<sqlx::postgres::PgConnectOptions>()
        .map_err(|e| e.to_string())?
        .options([
            ("default_transaction_read_only", "on"),
            ("statement_timeout", &STATEMENT_TIMEOUT_MS.to_string()),
        ]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_millis(4000))
        .connect_with(opts)
        .await
        .map_err(|e| e.to_string())?;
    let mut guard = POOLS.lock().unwrap();
    guard.get_or_insert_with(HashMap::new).insert(name.to_string(), pool.clone());
    Ok(pool)
}

async fn list_tables(name: &str) -> Result<Vec<String>, String> {
    {
        let guard = TABLE_CACHE.lock().unwrap();
        if let Some(m) = guard.as_ref() {
            if let Some((at, tables)) = m.get(name) {
                if at.elapsed() < TABLE_CACHE_TTL {
                    return Ok(tables.clone());
                }
            }
        }
    }
    let pool = pool_for(name).await?;
    let rows = sqlx::query(
        "SELECT table_schema || '.' || table_name AS name \
         FROM information_schema.tables \
         WHERE table_type = 'BASE TABLE' \
           AND table_schema NOT IN ('pg_catalog', 'information_schema') \
         ORDER BY 1 LIMIT 150",
    )
    .fetch_all(&pool)
    .await
    .map_err(|e| e.to_string())?;
    let tables: Vec<String> = rows.iter().map(|r| r.get::<String, _>("name")).collect();
    let mut guard = TABLE_CACHE.lock().unwrap();
    guard.get_or_insert_with(HashMap::new).insert(name.to_string(), (Instant::now(), tables.clone()));
    Ok(tables)
}

async fn columns_for_tables(name: &str, table_names: &[String]) -> Vec<Value> {
    if table_names.is_empty() {
        return vec![];
    }
    let bare: Vec<String> = table_names.iter().map(|t| t.split('.').next_back().unwrap_or(t).to_string()).collect();
    let pool = match pool_for(name).await {
        Ok(p) => p,
        Err(_) => return vec![],
    };
    let rows = sqlx::query(
        "SELECT table_schema || '.' || table_name AS \"table\", column_name, data_type \
         FROM information_schema.columns \
         WHERE table_name = ANY($1) AND table_schema NOT IN ('pg_catalog','information_schema') \
         ORDER BY table_schema, table_name, ordinal_position LIMIT 200",
    )
    .bind(&bare)
    .fetch_all(&pool)
    .await;
    match rows {
        Ok(rs) => rs.iter().map(pg_row_to_json).collect(),
        Err(_) => vec![],
    }
}

pub fn tables_referenced(sql: &str) -> Vec<String> {
    let mut names = vec![];
    let lower = sql.to_lowercase();
    let bytes = lower.as_bytes();
    for kw in ["from", "join"] {
        let mut start = 0;
        while let Some(pos) = lower[start..].find(kw) {
            let i = start + pos;
            // word boundary before
            let prev_ok = i == 0 || !(bytes[i - 1] as char).is_alphanumeric() && bytes[i - 1] != b'_';
            let after = i + kw.len();
            let ws_ok = after < bytes.len() && (bytes[after] as char).is_whitespace();
            if prev_ok && ws_ok {
                // capture [a-z_][a-z0-9_.]* after whitespace
                let mut j = after;
                while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                    j += 1;
                }
                let s = j;
                while j < bytes.len() {
                    let c = bytes[j] as char;
                    if c.is_alphanumeric() || c == '_' || c == '.' {
                        j += 1;
                    } else {
                        break;
                    }
                }
                if j > s {
                    let cand = &sql[s..j];
                    if cand.chars().next().map(|c| c.is_ascii_lowercase() || c == '_').unwrap_or(false) {
                        let c = cand.to_string();
                        if !names.contains(&c) {
                            names.push(c);
                        }
                    }
                }
            }
            start = i + kw.len();
        }
    }
    names.truncate(3);
    names
}

/// parsePlan: extract first {...}, JSON parse, keep queries with a string sql and
/// an allowed source, capped at MAX_QUERIES_PER_QUESTION.
pub fn parse_plan(raw: &str, allowed: &[String]) -> Vec<(String, String)> {
    let start = match raw.find('{') {
        Some(s) => s,
        None => return vec![],
    };
    let end = match raw.rfind('}') {
        Some(e) => e,
        None => return vec![],
    };
    if end < start {
        return vec![];
    }
    let parsed: Value = match serde_json::from_str(&raw[start..=end]) {
        Ok(v) => v,
        Err(_) => return vec![],
    };
    let queries = parsed.get("queries").and_then(|q| q.as_array()).cloned().unwrap_or_default();
    let mut out = vec![];
    for q in queries {
        let sql = q.get("sql").and_then(|s| s.as_str());
        let source = q.get("source").and_then(|s| s.as_str());
        if let (Some(sql), Some(source)) = (sql, source) {
            if allowed.iter().any(|a| a == source) {
                out.push((source.to_string(), sql.to_string()));
                if out.len() >= MAX_QUERIES_PER_QUESTION {
                    break;
                }
            }
        }
    }
    out
}

fn format_result(rows: &[sqlx::postgres::PgRow]) -> Value {
    let columns: Vec<String> = if let Some(r0) = rows.first() {
        r0.columns().iter().map(|c| c.name().to_string()).collect()
    } else {
        vec![]
    };
    let total = rows.len();
    let out_rows: Vec<Value> = rows
        .iter()
        .take(MAX_ROWS_TO_MODEL)
        .map(|row| {
            let obj = pg_row_to_json(row);
            let mut m = serde_json::Map::new();
            if let Value::Object(src) = obj {
                for (k, v) in src {
                    let v2 = match v {
                        Value::Array(_) | Value::Object(_) => Value::String(v.to_string()),
                        Value::String(s) if s.chars().count() > MAX_CELL_CHARS => {
                            Value::String(format!("{}…", s.chars().take(MAX_CELL_CHARS).collect::<String>()))
                        }
                        other => other,
                    };
                    m.insert(k, v2);
                }
            }
            Value::Object(m)
        })
        .collect();
    json!({
        "columns": columns,
        "rows": out_rows,
        "row_count": total,
        "truncated": total > MAX_ROWS_TO_MODEL,
    })
}

/// Ask the model to plan read-only SQL. Returns [(source, sql)].
pub async fn plan_live_queries(st: &AppState, question: &str, sources: &[SourceDef]) -> Vec<(String, String)> {
    let mut catalog = vec![];
    for def in sources {
        match list_tables(&def.name).await {
            Ok(tables) => catalog.push(format!("### {}\n{}\nTables: {}", def.name, def.description, tables.join(", "))),
            Err(e) => {
                crate::log_err(&format!("live-data listTables {}", def.name), &e);
                continue;
            }
        }
    }
    if catalog.is_empty() {
        return vec![];
    }
    let system = format!(
        "You plan read-only SQL lookups against live PostgreSQL databases to answer an operations question. \
         Decide whether live data would materially improve the answer. Most documentation/history questions need NO queries. \
         Respond with ONLY a JSON object, no markdown: {{\"queries\": [{{\"source\": \"<source name>\", \"sql\": \"<single SELECT statement>\"}}]}} \
         — at most {MAX_QUERIES_PER_QUESTION} queries, or {{\"queries\": []}} if live data is not needed. \
         Rules: single SELECT or WITH statement per query, no semicolons, always aggregate or LIMIT (max 50 rows are shown), \
         only tables listed below, never SELECT password/token/secret columns."
    );
    let user = format!("Available live databases:\n\n{}\n\n---\n\nQuestion: {question}", catalog.join("\n\n"));
    let raw = match call_deepseek(st, &system, &user).await {
        Ok(r) => r,
        Err(e) => {
            crate::log_err("live-data plan model", &e);
            return vec![];
        }
    };
    let allowed: Vec<String> = sources.iter().map(|s| s.name.to_string()).collect();
    parse_plan(&raw, &allowed)
}

async fn execute_one(st: &AppState, source: &str, sql: &str) -> Value {
    let base = |extra: Value| {
        let mut m = json!({ "source": source, "sql": sql });
        if let (Value::Object(a), Value::Object(b)) = (&mut m, extra) {
            for (k, v) in b {
                a.insert(k, v);
            }
        }
        m
    };
    let run = |sql_to_run: String| async move {
        let checked = ensure_row_limit(&validate_live_sql(&sql_to_run)?, DEFAULT_ROW_LIMIT);
        let pool = pool_for(source).await?;
        let rows = sqlx::query(&checked).fetch_all(&pool).await.map_err(|e| e.to_string())?;
        Ok::<Value, String>(format_result(&rows))
    };
    match run(sql.to_string()).await {
        Ok(fmt) => {
            let mut m = base(json!({ "ok": true }));
            if let (Value::Object(a), Value::Object(f)) = (&mut m, fmt) {
                for (k, v) in f {
                    a.insert(k, v);
                }
            }
            m
        }
        Err(first_err) => {
            // one repair round
            let cols = columns_for_tables(source, &tables_referenced(sql)).await;
            let repair_user = format!(
                "Failed SQL (source {source}): {sql}\nError: {first_err}\nColumns of referenced tables: {}",
                serde_json::to_string(&cols).unwrap_or_default()
            );
            let fixed = match call_deepseek(
                st,
                "You fix a failed read-only PostgreSQL query. Respond with ONLY a JSON object: {\"sql\": \"<corrected single SELECT statement>\"} or {\"sql\": \"\"} if it cannot be fixed.",
                &repair_user,
            )
            .await
            {
                Ok(r) => {
                    let s = r.find('{').and_then(|a| r.rfind('}').map(|b| (a, b)));
                    s.and_then(|(a, b)| serde_json::from_str::<Value>(&r[a..=b]).ok())
                        .and_then(|v| v.get("sql").and_then(|x| x.as_str()).map(|s| s.to_string()))
                        .unwrap_or_default()
                }
                Err(_) => String::new(),
            };
            if fixed.is_empty() {
                return base(json!({ "ok": false, "error": first_err }));
            }
            match run(fixed.clone()).await {
                Ok(fmt) => {
                    let mut m = json!({ "source": source, "sql": fixed, "ok": true, "repaired": true });
                    if let (Value::Object(a), Value::Object(f)) = (&mut m, fmt) {
                        for (k, v) in f {
                            a.insert(k, v);
                        }
                    }
                    m
                }
                Err(repair_err) => base(json!({ "ok": false, "error": format!("{first_err} (repair failed: {repair_err})") })),
            }
        }
    }
}

pub async fn execute_plan(st: &AppState, plan: &[(String, String)]) -> Vec<Value> {
    let mut results = vec![];
    for (source, sql) in plan {
        results.push(execute_one(st, source, sql).await);
    }
    results
}

pub fn live_context_block(results: &[Value]) -> String {
    results
        .iter()
        .map(|r| {
            let source = r.get("source").and_then(|s| s.as_str()).unwrap_or("");
            let sql = r.get("sql").and_then(|s| s.as_str()).unwrap_or("");
            let header = format!("--- Live database result: {source} ---\nSQL: {sql}");
            if !r.get("ok").and_then(|o| o.as_bool()).unwrap_or(false) {
                let e = r.get("error").and_then(|e| e.as_str()).unwrap_or("");
                return format!("{header}\nQuery failed: {e}");
            }
            let rc = r.get("row_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let note = if r.get("truncated").and_then(|t| t.as_bool()).unwrap_or(false) {
                format!("\n(showing first {MAX_ROWS_TO_MODEL} of {rc} rows)")
            } else {
                String::new()
            };
            let rows = r.get("rows").cloned().unwrap_or(json!([]));
            format!("{header}\nRows ({rc}){note}:\n{}", serde_json::to_string(&rows).unwrap_or_default())
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The response `live_data` array: the picked fields, in order.
pub fn response_live_data(results: &[Value]) -> Value {
    Value::Array(
        results
            .iter()
            .map(|r| {
                let mut m = serde_json::Map::new();
                for k in ["source", "sql", "ok", "row_count", "truncated", "repaired", "error"] {
                    if let Some(v) = r.get(k) {
                        m.insert(k.to_string(), v.clone());
                    } else {
                        m.insert(k.to_string(), Value::Null);
                    }
                }
                Value::Object(m)
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_plan_filters_source_and_caps() {
        let raw = "noise {\"queries\":[{\"source\":\"app-prod\",\"sql\":\"SELECT 1\"},{\"source\":\"evil\",\"sql\":\"SELECT 2\"},{\"source\":\"support-db\",\"sql\":\"SELECT 3\"},{\"source\":\"app-prod\",\"sql\":\"SELECT 4\"}]} tail";
        let allowed = vec!["app-prod".to_string(), "support-db".to_string()];
        let plan = parse_plan(raw, &allowed);
        assert_eq!(plan.len(), 2); // capped at MAX_QUERIES_PER_QUESTION, evil dropped
        assert_eq!(plan[0], ("app-prod".to_string(), "SELECT 1".to_string()));
        assert_eq!(plan[1], ("support-db".to_string(), "SELECT 3".to_string()));
    }
    #[test]
    fn parse_plan_empty_on_garbage() {
        assert!(parse_plan("no json here", &["x".into()]).is_empty());
        assert!(parse_plan("{\"queries\":[]}", &["x".into()]).is_empty());
    }
    #[test]
    fn tables_referenced_extracts() {
        let t = tables_referenced("SELECT * FROM public.users u JOIN auth.sessions s ON true");
        assert!(t.contains(&"public.users".to_string()));
        assert!(t.contains(&"auth.sessions".to_string()));
    }
    #[test]
    fn sources_gating() {
        std::env::set_var(
            "KURT_LIVE_SOURCES",
            r#"[{"name":"app-prod","env_var":"KURT_LIVE_DB_APP_PROD","project":"my-app","admin_only":false,"description":"app"},{"name":"users-db","env_var":"KURT_LIVE_DB_USERS","admin_only":true,"description":"users"}]"#,
        );
        std::env::set_var("KURT_LIVE_DB_APP_PROD", "postgres://x");
        std::env::set_var("KURT_LIVE_DB_USERS", "postgres://x");
        let admin = sources_for_request(true, |_| true);
        assert!(admin.iter().any(|s| s.name == "users-db"));
        let user = sources_for_request(false, |p| p == "my-app");
        assert!(user.iter().any(|s| s.name == "app-prod"));
        assert!(!user.iter().any(|s| s.admin_only));
        std::env::remove_var("KURT_LIVE_SOURCES");
        std::env::remove_var("KURT_LIVE_DB_APP_PROD");
        std::env::remove_var("KURT_LIVE_DB_USERS");
    }
    #[tokio::test]
    async fn live_exec_real_db_when_configured() {
        let url = match std::env::var("KURT_TEST_LIVE_URL") { Ok(u) if !u.is_empty() => u, _ => return };
        std::env::set_var(
            "KURT_LIVE_SOURCES",
            r#"[{"name":"app-prod","env_var":"KURT_LIVE_DB_APP_PROD","project":"my-app","admin_only":false,"description":"app"}]"#,
        );
        std::env::set_var("KURT_LIVE_DB_APP_PROD", &url);
        assert!(validate_live_sql("update users set x=1").is_err());
        let sql = ensure_row_limit(&validate_live_sql("select 1 as n, 'hi' as s").unwrap(), DEFAULT_ROW_LIMIT);
        let pool = pool_for("app-prod").await.expect("pool");
        let rows = sqlx::query(&sql).fetch_all(&pool).await.expect("query");
        let fmt = format_result(&rows);
        assert_eq!(fmt["row_count"], 1);
        assert_eq!(fmt["rows"][0]["n"], 1);
        assert_eq!(fmt["rows"][0]["s"], "hi");
        let w = sqlx::query("create temp table t_ro_probe(x int)").execute(&pool).await;
        assert!(w.is_err(), "read-only pool must reject DDL/writes");
        std::env::remove_var("KURT_LIVE_SOURCES");
        std::env::remove_var("KURT_LIVE_DB_APP_PROD");
    }
}
