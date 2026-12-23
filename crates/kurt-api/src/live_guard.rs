//! Security-critical read-only SQL guard for Kurt live_data.
//! Core validation and LIMIT detection are formally verified in Fang
//! (`kurt_sql_guard.fg` -> `crate::fang_sql_guard`).

use crate::fang_sql_guard;

const MAX_SQL_LEN: usize = 8192;
const DEFAULT_ROW_LIMIT: u32 = 100;

fn forbidden_label(code: u8) -> &'static str {
    match code {
        10 => "insert",
        11 => "update",
        12 => "delete",
        13 => "merge",
        14 => "drop",
        15 => "alter",
        16 => "create",
        17 => "grant",
        18 => "revoke",
        19 => "truncate",
        20 => "copy",
        21 => "vacuum",
        22 => "call",
        23 => "do",
        24 => "set",
        25 => "reset",
        26 => "listen",
        27 => "notify",
        28 => "refresh",
        29 => "lock",
        30 => "set_config",
        31 => "pg_terminate_backend",
        32 => "security definer",
        _ => "forbidden",
    }
}

/// Validates read-only SQL using the Fang-proved guard kernel.
pub fn validate_live_sql(raw: &str) -> Result<String, String> {
    if raw.len() > MAX_SQL_LEN {
        return Err(format!("SQL exceeds max allowed length ({MAX_SQL_LEN} bytes)"));
    }
    let code = fang_sql_guard::validate_live_sql_bytes(raw.as_bytes());
    match code {
        0 => {
            let mut sql = raw.trim().to_string();
            if sql.ends_with(';') {
                sql = sql[..sql.len() - 1].trim().to_string();
            }
            Ok(sql)
        }
        1 => Err("empty SQL".into()),
        2 => Err("multiple statements are not allowed".into()),
        3 => Err("only SELECT/WITH statements are allowed".into()),
        other => Err(format!("forbidden keyword in SQL: {}", forbidden_label(other))),
    }
}

/// Wraps unbounded queries in a LIMIT using the Fang-proved clause detector and clamp.
pub fn ensure_row_limit(sql: &str, limit: u32) -> String {
    let clamped = fang_sql_guard::clamp_row_limit(limit);
    if sql.len() <= MAX_SQL_LEN && fang_sql_guard::has_limit_clause_bytes(sql.as_bytes()) {
        return sql.to_string();
    }
    format!("SELECT * FROM ({sql}) kurt_live_limited LIMIT {clamped}")
}

#[allow(dead_code)]
pub fn ensure_row_limit_default(sql: &str) -> String {
    ensure_row_limit(sql, DEFAULT_ROW_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_plain_select() {
        assert_eq!(validate_live_sql("SELECT 1").unwrap(), "SELECT 1");
        assert_eq!(
            validate_live_sql("  with x as (select 1) select * from x ; ").unwrap(),
            "with x as (select 1) select * from x"
        );
    }

    #[test]
    fn blocks_non_select() {
        assert!(validate_live_sql("SHOW TABLES").is_err());
        assert!(validate_live_sql("").is_err());
    }

    #[test]
    fn blocks_multiple_statements() {
        assert!(validate_live_sql("SELECT 1; SELECT 2").unwrap_err().contains("multiple"));
    }

    #[test]
    fn blocks_forbidden_keywords() {
        for bad in ["select 1; drop table t", "SELECT * FROM t; delete from t"] {
            assert!(validate_live_sql(bad).is_err());
        }
        assert!(validate_live_sql("with x as (insert into t values (1) returning *) select * from x").is_err());
        assert!(validate_live_sql("select pg_terminate_backend(1)").unwrap_err().contains("pg_terminate_backend"));
        assert!(validate_live_sql("select 1 -- create").is_err());
    }

    #[test]
    fn forbidden_is_word_bounded() {
        assert!(validate_live_sql("select created_at from users").is_ok());
        assert!(validate_live_sql("select updated_at from d").is_ok());
    }

    #[test]
    fn security_definer_blocked() {
        assert!(validate_live_sql("select 1 from f() security definer").is_err());
    }

    #[test]
    fn security_definer_blocked_after_earlier_security_word() {
        assert!(validate_live_sql("SELECT 'security' AS a FROM f() security definer").is_err());
    }

    #[test]
    fn rejects_oversized_sql() {
        let big = format!("SELECT '{}'", "a".repeat(MAX_SQL_LEN + 10));
        assert!(validate_live_sql(&big).unwrap_err().contains("length"));
    }

    #[test]
    fn row_limit_wrapping() {
        assert_eq!(
            ensure_row_limit("select * from t", 100),
            "SELECT * FROM (select * from t) kurt_live_limited LIMIT 100"
        );
        assert_eq!(ensure_row_limit("select * from t limit 5", 100), "select * from t limit 5");
    }
}
