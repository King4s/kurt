// Environment-driven configuration for kurt-api.
use std::collections::HashMap;

pub fn env_str(name: &str) -> String {
    std::env::var(name).unwrap_or_default().trim().to_string()
}

fn env_or(name: &str, default: &str) -> String {
    let v = env_str(name);
    if v.is_empty() { default.to_string() } else { v }
}

#[derive(Clone, Debug)]
pub struct IngestRoot {
    pub root: String,
    pub source_prefix: String,
}

#[derive(Clone)]
pub struct Config {
    pub port: u16,
    pub database_url: String,
    pub ai_gateway_url: String,
    pub ai_gateway_service_key: String,
    pub deepseek_model: String,
    pub disable_semantic_ranking: bool,
    pub write_root: String,
    pub ingest_roots: Vec<IngestRoot>,
    /// Minutes between background auto-ingest ticks (`KURT_AUTO_INGEST_MINS`, 0 = disabled).
    pub auto_ingest_mins: u64,
    pub extra_project_paths: HashMap<String, Vec<String>>,
    pub project_aliases: HashMap<String, String>,
    /// Optional sorted `(prefix, canonical_project_name)` rules from `KURT_SCOPE_PREFIX_RULES`
    /// (longest prefix first) for detecting mis-scoped fact subjects.
    pub scope_prefix_rules: Vec<(String, String)>,
    // Agent API key auth
    pub agent_keys: String,
    pub admin_keys: String,
    pub key_projects_json: String,
    // Read-only live database augmentation
    #[allow(dead_code)]
    pub live_data_enabled: bool,
    /// Forgejo/Gitea webhook HMAC secret (`KURT_FORGE_WEBHOOK_SECRET`).
    pub forge_webhook_secret: String,
    /// Only events from this organisation are accepted.
    pub forge_webhook_org: String,
    /// Bounded, in-memory replay window for webhook delivery UUIDs.
    pub forge_webhook_delivery_ttl_secs: u64,
    /// Maximum number of live delivery UUID reservations (fails closed when full).
    pub forge_webhook_delivery_capacity: usize,
}

impl Config {
    pub fn from_env() -> Self {
        let write_root = env_or("KURT_WRITE_ROOT", "./data/knowledge");
        Config {
            port: env_or("PORT", "3115").parse().unwrap_or(3115),
            database_url: env_str("DATABASE_URL"),
            ai_gateway_url: env_or("AI_GATEWAY_URL", "http://127.0.0.1:3114"),
            ai_gateway_service_key: env_str("AI_GATEWAY_SERVICE_KEY"),
            deepseek_model: env_str("DEEPSEEK_MODEL"),
            disable_semantic_ranking: env_str("KURT_DISABLE_SEMANTIC_RANKING") == "1",
            ingest_roots: parse_ingest_roots(&write_root),
            write_root,
            auto_ingest_mins: env_or("KURT_AUTO_INGEST_MINS", "15").parse().unwrap_or(15),
            extra_project_paths: parse_extra_project_paths(&env_str("KURT_PROJECT_EXTRA_PATHS")),
            project_aliases: parse_project_aliases(&env_str("KURT_PROJECT_ALIASES")),
            scope_prefix_rules: parse_scope_prefix_rules(&env_str("KURT_SCOPE_PREFIX_RULES")),
            agent_keys: env_str("AGENT_API_KEYS"),
            admin_keys: env_str("AGENT_ADMIN_API_KEYS"),
            key_projects_json: env_str("AGENT_API_KEY_PROJECTS"),
            live_data_enabled: matches!(env_str("KURT_LIVE_DATA").as_str(), "1" | "true" | "yes" | "on"),
            forge_webhook_secret: env_str("KURT_FORGE_WEBHOOK_SECRET"),
            forge_webhook_org: env_or("KURT_FORGE_WEBHOOK_ORG", "my-org"),
            forge_webhook_delivery_ttl_secs: env_bounded_u64(
                "KURT_FORGE_WEBHOOK_DELIVERY_TTL_SECS",
                3600,
                60,
                86_400,
            ),
            forge_webhook_delivery_capacity: env_bounded_u64(
                "KURT_FORGE_WEBHOOK_DELIVERY_CAPACITY",
                4096,
                16,
                65_536,
            ) as usize,
        }
    }
}

fn env_bounded_u64(name: &str, default: u64, min: u64, max: u64) -> u64 {
    match env_str(name).parse::<u64>() {
        Ok(v) if (min..=max).contains(&v) => v,
        _ => default,
    }
}

/// Parses `KURT_INGEST_ROOTS` JSON array `[{"root":"...","source_prefix":"..."}]`.
/// Defaults to the single configured `write_root` with an empty prefix.
fn parse_ingest_roots(default_write_root: &str) -> Vec<IngestRoot> {
    let raw = env_str("KURT_INGEST_ROOTS");
    if !raw.is_empty() {
        if let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(&raw) {
            let mut out = vec![];
            for it in items {
                let root = it.get("root").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let sp = it.get("source_prefix").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if !root.is_empty() {
                    out.push(IngestRoot { root, source_prefix: sp });
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    vec![IngestRoot {
        root: default_write_root.to_string(),
        source_prefix: String::new(),
    }]
}

/// Parses `KURT_PROJECT_EXTRA_PATHS` JSON object `{"ProjectName":["/abs/path",...]}`.
fn parse_extra_project_paths(raw: &str) -> HashMap<String, Vec<String>> {
    let mut merged: HashMap<String, Vec<String>> = HashMap::new();
    if raw.is_empty() {
        return merged;
    }
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) {
        for (name, paths) in map {
            if let Some(arr) = paths.as_array() {
                let valid: Vec<String> = arr
                    .iter()
                    .filter_map(|p| p.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if valid.is_empty() {
                    continue;
                }
                let entry = merged.entry(name).or_default();
                for v in valid {
                    if !entry.contains(&v) {
                        entry.push(v);
                    }
                }
            }
        }
    }
    merged
}

/// Parses `KURT_PROJECT_ALIASES` JSON object `{"alias":"Canonical Name"}`.
fn parse_project_aliases(raw: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    if !raw.is_empty() {
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) {
            for (k, v) in map {
                if let Some(vs) = v.as_str() {
                    m.insert(k.trim().to_lowercase(), vs.trim().to_string());
                }
            }
        }
    }
    m
}

fn parse_scope_prefix_rules(raw: &str) -> Vec<(String, String)> {
    let mut rules = Vec::new();
    if raw.is_empty() {
        return rules;
    }
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) {
        for (k, v) in map {
            if let Some(target) = v.as_str() {
                let prefix = k.trim().to_ascii_lowercase();
                let proj = target.trim().to_string();
                if !prefix.is_empty() && !proj.is_empty() {
                    rules.push((prefix, proj));
                }
            }
        }
    }
    rules.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    rules
}

pub fn canonical_project_name(cfg: &Config, name: &str) -> String {
    let trimmed = name.trim();
    let key = trimmed
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    cfg.project_aliases
        .get(&key)
        .cloned()
        .unwrap_or_else(|| trimmed.to_string())
}
