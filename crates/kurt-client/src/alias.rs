//! Safe wrappers around Fang-proved `fang_gate.rs` + env/config-driven project alias mapping.

use crate::fang_gate;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_GATE_BYTES: usize = 8192;

fn bounded_prefix(text: &str) -> &[u8] {
    let b = text.as_bytes();
    if b.len() <= MAX_GATE_BYTES {
        b
    } else {
        &b[..MAX_GATE_BYTES]
    }
}

fn load_aliases() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    // Optional `[aliases]` section in kurt.toml
    for (k, v) in crate::read_section("aliases") {
        let key = k.trim().to_lowercase();
        let val = v.trim();
        if !key.is_empty() && !val.is_empty() {
            map.insert(key, val.to_string());
        }
    }
    // Optional `KURT_PROJECT_ALIASES` JSON object overrides config file
    if let Ok(raw) = std::env::var("KURT_PROJECT_ALIASES") {
        if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(&raw) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    let key = k.trim().to_lowercase();
                    let val = s.trim();
                    if !key.is_empty() && !val.is_empty() {
                        map.insert(key, val.to_string());
                    }
                }
            }
        }
    }
    map
}

fn is_term_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn contains_whole_term(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return false;
    }
    let hb = haystack_lower.as_bytes();
    let nlen = needle_lower.len();
    let mut offset = 0;
    while let Some(rel) = haystack_lower[offset..].find(needle_lower) {
        let start = offset + rel;
        let end = start + nlen;
        let before_ok = start == 0 || !is_term_char(hb[start - 1]);
        let after_ok = end == hb.len() || !is_term_char(hb[end]);
        if before_ok && after_ok {
            return true;
        }
        let step = haystack_lower[start..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        offset = start + step;
    }
    false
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

/// Deterministic whole-term project inference from an alias map.
/// Returns `Some(canonical)` iff exactly one distinct canonical project matches
/// on whole-term boundaries; returns `None` when zero or multiple projects match.
pub fn infer_project_from_map(text: &str, aliases: &BTreeMap<String, String>) -> Option<String> {
    let lower = text.to_lowercase();
    let mut matched: BTreeSet<String> = BTreeSet::new();
    for (alias, canonical) in aliases {
        let alias_norm = alias.trim().to_lowercase();
        let canonical_norm = canonical.trim();
        if alias_norm.len() < 3 || canonical_norm.is_empty() {
            continue;
        }
        if contains_whole_term(&lower, &alias_norm) {
            matched.insert(canonical_norm.to_string());
        }
    }
    if matched.len() == 1 {
        matched.into_iter().next()
    } else {
        None
    }
}

/// Infers a canonical project name from free text using whole-term matching.
/// Returns `None` if no alias matches or if multiple distinct projects match.
pub fn infer_project(text: &str) -> Option<String> {
    let aliases = load_aliases();
    infer_project_from_map(text, &aliases)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn whole_term_inference_is_deterministic_and_avoids_prefix_collision() {
        let aliases = map(&[("app", "App"), ("apple", "Apple")]);
        for _ in 0..100 {
            assert_eq!(
                infer_project_from_map("apple notes", &aliases),
                Some("Apple".to_string())
            );
            assert_eq!(
                infer_project_from_map("app notes", &aliases),
                Some("App".to_string())
            );
        }
    }

    #[test]
    fn ambiguous_matches_return_none_unless_same_canonical_project() {
        let distinct = map(&[("app", "App"), ("apple", "Apple")]);
        assert_eq!(infer_project_from_map("app and apple", &distinct), None);

        let same = map(&[("foo", "Shared"), ("bar", "Shared")]);
        assert_eq!(
            infer_project_from_map("foo and bar", &same),
            Some("Shared".to_string())
        );
    }

    #[test]
    fn respects_punctuation_slash_and_hyphen_boundaries() {
        let aliases = map(&[("app", "App"), ("apple", "Apple"), ("my-app", "My App")]);
        assert_eq!(
            infer_project_from_map("(apple)!", &aliases),
            Some("Apple".to_string())
        );
        assert_eq!(
            infer_project_from_map("apple/docs", &aliases),
            Some("Apple".to_string())
        );
        assert_eq!(
            infer_project_from_map("my-app notes", &aliases),
            Some("My App".to_string())
        );
    }

    #[test]
    fn ignores_short_aliases_and_substring_only_hits() {
        let aliases = map(&[("ap", "Short"), ("app", "App")]);
        assert_eq!(infer_project_from_map("ap notes", &aliases), None);
        assert_eq!(infer_project_from_map("happy camper", &aliases), None);
    }
}
