//! Safe wrappers around Fang-proved `fang_gate.rs` + env/config-driven project alias mapping.

use crate::fang_gate;
use std::collections::HashMap;

pub const MAX_GATE_BYTES: usize = 8192;

fn bounded_prefix(text: &str) -> &[u8] {
    let b = text.as_bytes();
    if b.len() <= MAX_GATE_BYTES {
        b
    } else {
        &b[..MAX_GATE_BYTES]
    }
}

fn load_aliases() -> HashMap<String, String> {
    let mut map = HashMap::new();
    // Optional `[aliases]` section in kurt.toml
    for (k, v) in crate::read_section("aliases") {
        map.insert(k.to_lowercase(), v);
    }
    // Optional `KURT_PROJECT_ALIASES` JSON object overrides config file
    if let Ok(raw) = std::env::var("KURT_PROJECT_ALIASES") {
        if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(&raw) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    let s = s.trim();
                    if !s.is_empty() {
                        map.insert(k.trim().to_lowercase(), s.to_string());
                    }
                }
            }
        }
    }
    map
}

/// Normalizes short/lowercase project aliases using `KURT_PROJECT_ALIASES` and `[aliases]`
/// in `kurt.toml`. Unknown or already-canonical names pass through trimmed unchanged.
pub fn normalize_project_alias(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let aliases = load_aliases();
    let key = trimmed.to_lowercase();
    aliases.get(&key).cloned().unwrap_or_else(|| trimmed.to_string())
}

/// Infers a project name from free text when an alias key matches as a case-insensitive substring.
pub fn infer_project(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let aliases = load_aliases();
    for (alias, canonical) in aliases {
        if alias.len() >= 3 && lower.contains(&alias) {
            return Some(canonical);
        }
    }
    None
}

pub fn should_inject_kurt(
    msg: &str,
    is_first_turn: bool,
    secs_since_last: u64,
    cooldown_secs: u64,
    skip_profile: bool,
) -> u8 {
    fang_gate::should_inject_kurt(
        bounded_prefix(msg),
        is_first_turn,
        secs_since_last,
        cooldown_secs,
        skip_profile,
    )
}

pub fn clamp_context_budget(requested_chars: usize) -> usize {
    fang_gate::clamp_context_budget(requested_chars)
}

pub fn fact_freshness_bucket(age_days: u32, stale_threshold_days: u32) -> u8 {
    fang_gate::fact_freshness_bucket(age_days, stale_threshold_days.clamp(2, 3650))
}

/// Returns true when `profile` is listed in `KURT_HOOK_SKIP_PROFILES` (comma-separated).
pub fn is_skipped_profile(profile: &str) -> bool {
    let target = profile.trim().to_lowercase();
    if target.is_empty() {
        return false;
    }
    std::env::var("KURT_HOOK_SKIP_PROFILES")
        .unwrap_or_default()
        .split(',')
        .any(|p| p.trim().eq_ignore_ascii_case(&target))
}
