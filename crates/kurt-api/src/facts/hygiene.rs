// Generic fact hygiene checks: trust classification, project-scope mismatch
// detection (driven strictly by registered `agent_projects` + optional env
// `KURT_SCOPE_PREFIX_RULES`), and trailing version/date drift detection.
//
// Mirrors the formally verified contracts in `fang/kurt_fact_hygiene.fg`.

use std::collections::{HashMap, HashSet};

/// Trust-tier codes matching `fang/kurt_fact_hygiene.fg`.
#[allow(dead_code)]
pub(crate) const TIER_MIS_SCOPED: u8 = 0;
#[allow(dead_code)]
pub(crate) const TIER_STALE: u8 = 1;
#[allow(dead_code)]
pub(crate) const TIER_MANUAL_FRESH: u8 = 2;
#[allow(dead_code)]
pub(crate) const TIER_VERIFIED_FRESH: u8 = 3;

const STOPWORDS: &[&str] = &[
    "software", "suite", "agent", "engine", "app", "web", "server", "service",
    "list", "gui", "manual", "studio", "workstation", "system", "knowledge",
    "installer", "bot", "com", "org", "net", "dev", "pro", "the", "and",
    "for", "api", "cli", "mcp", "hub",
];

/// Returns `true` when `verified_against` cites an objective runtime/artifact source
/// (`file`, `db`, `api`, `container`), `false` for `manual` or unknown kinds.
pub(crate) fn is_verified_source(verified_against: &str) -> bool {
    let kind = verified_against
        .split_once(':')
        .map(|(k, _)| k)
        .unwrap_or(verified_against)
        .trim();
    matches!(kind, "file" | "db" | "api" | "container")
}

/// Classifies a fact into one of the four trust tiers verified in Fang-Blood.
#[allow(dead_code)]
pub(crate) fn classify_fact_trust(
    is_stale: bool,
    verified_against: &str,
    is_mis_scoped: bool,
) -> &'static str {
    if is_mis_scoped {
        return "mis_scoped";
    }
    if is_stale {
        return "stale";
    }
    if is_verified_source(verified_against) {
        return "verified_fresh";
    }
    "manual_fresh"
}

/// Extracts lowercase alphanumeric tokens (>= 3 chars) excluding generic stopwords.
pub(crate) fn project_tokens(project_name: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in project_name.split(|c: char| !c.is_ascii_alphanumeric()) {
        let tok = raw.to_ascii_lowercase();
        if tok.len() >= 3 && !STOPWORDS.contains(&tok.as_str()) && seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out
}

/// Detects whether a fact's `subject` belongs to a different registered project.
///
/// Order:
/// 1. Optional env `prefix_rules` (`KURT_SCOPE_PREFIX_RULES`), pre-sorted longest-first.
/// 2. Unique single-owner project tokens matched against the first two `/`-segments.
pub(crate) fn detect_scope_mismatch(
    subject: &str,
    actual_project: Option<&str>,
    known_projects: &[String],
    prefix_rules: &[(String, String)],
) -> Option<(String, String)> {
    let subj_lower = subject.trim().to_ascii_lowercase();
    if subj_lower.is_empty() {
        return None;
    }
    let actual_norm = actual_project
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    // 1. Explicit prefix rules (longest match wins; rules are sorted desc by length).
    for (prefix, target) in prefix_rules {
        let p = prefix.trim().to_ascii_lowercase();
        if p.is_empty() {
            continue;
        }
        let matches = if p.ends_with('/') {
            subj_lower.starts_with(&p)
        } else {
            subj_lower == p || subj_lower.starts_with(&format!("{p}/"))
        };
        if matches {
            let resolved = known_projects
                .iter()
                .find(|kp| kp.eq_ignore_ascii_case(target))?;
            if actual_norm.as_deref() == Some(resolved.to_ascii_lowercase().as_str()) {
                return None;
            }
            return Some((
                resolved.clone(),
                format!("prefix rule '{}' maps to '{}'", p.trim_end_matches('/'), resolved),
            ));
        }
    }

    // 2. Fallback: unique single-owner tokens derived dynamically from registered projects.
    let mut token_owners: HashMap<String, Option<String>> = HashMap::new();
    let mut actual_tokens: HashSet<String> = HashSet::new();
    for kp in known_projects {
        let is_actual = actual_norm.as_deref() == Some(kp.to_ascii_lowercase().as_str());
        for tok in project_tokens(kp) {
            if is_actual {
                actual_tokens.insert(tok.clone());
            }
            token_owners
                .entry(tok)
                .and_modify(|slot| {
                    if slot.as_deref() != Some(kp.as_str()) {
                        *slot = None;
                    }
                })
                .or_insert_with(|| Some(kp.clone()));
        }
    }

    let first_two: Vec<&str> = subj_lower
        .split('/')
        .filter(|s| !s.is_empty())
        .take(2)
        .collect();
    if first_two.is_empty() {
        return None;
    }

    // If any segment matches the actual project's own tokens, treat it as scoped correctly.
    for seg in &first_two {
        if project_tokens(seg).iter().any(|t| actual_tokens.contains(t)) {
            return None;
        }
    }

    for seg in &first_two {
        for tok in project_tokens(seg) {
            if let Some(Some(owner)) = token_owners.get(&tok) {
                if actual_norm.as_deref() != Some(owner.to_ascii_lowercase().as_str()) {
                    return Some((
                        owner.clone(),
                        format!("subject segment '{seg}' matches project '{owner}'"),
                    ));
                }
            }
        }
    }
    None
}

/// Returns `true` when the final `/`-segment contains a trailing version, date,
/// or revision token that prevents automatic superseding on future observations.
pub(crate) fn has_versioned_subject(subject: &str) -> bool {
    let last = subject
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if last.is_empty() {
        return false;
    }
    // Check bare v<digits> or v<digits>.<digits> (e.g. "v27", "v1.2.3")
    if is_v_digits(&last) || has_dotted_semver(&last) {
        return true;
    }
    let parts: Vec<&str> = last.split('-').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        let tail = parts[parts.len() - 1];
        if is_v_digits(tail) || is_yyyymmdd(tail) || has_dotted_semver(tail) {
            return true;
        }
        // Trailing -YYYY-MM-DD
        if parts.len() >= 4 {
            let y = parts[parts.len() - 3];
            let m = parts[parts.len() - 2];
            let d = parts[parts.len() - 1];
            if y.len() == 4
                && y.starts_with("202")
                && y.bytes().all(|b| b.is_ascii_digit())
                && m.len() == 2
                && m.bytes().all(|b| b.is_ascii_digit())
                && d.len() == 2
                && d.bytes().all(|b| b.is_ascii_digit())
            {
                return true;
            }
        }
        // Trailing -<d>-<d>-<d> (e.g. axios-1-22-0)
        if parts.len() >= 4 {
            let a = parts[parts.len() - 3];
            let b = parts[parts.len() - 2];
            let c = parts[parts.len() - 1];
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
            {
                return true;
            }
        }
    }
    false
}

fn is_v_digits(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('v') else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && rest.bytes().any(|b| b.is_ascii_digit())
}

fn is_yyyymmdd(s: &str) -> bool {
    s.len() == 8 && s.starts_with("202") && s.bytes().all(|b| b.is_ascii_digit())
}

fn has_dotted_semver(s: &str) -> bool {
    let segs: Vec<&str> = s.split('.').collect();
    segs.len() >= 3 && segs.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projects() -> Vec<String> {
        vec![
            "Alpha App".into(),
            "Beta Service".into(),
            "Gamma Suite".into(),
            "Core Infra".into(),
        ]
    }

    #[test]
    fn trust_tiers_match_fang_contract() {
        assert_eq!(classify_fact_trust(false, "file:/a/b", true), "mis_scoped");
        assert_eq!(classify_fact_trust(true, "db:main", false), "stale");
        assert_eq!(classify_fact_trust(false, "manual:note", false), "manual_fresh");
        assert_eq!(classify_fact_trust(false, "api:health", false), "verified_fresh");
        assert!(is_verified_source("container:web"));
        assert!(!is_verified_source("manual"));
    }

    #[test]
    fn detect_scope_mismatch_prefers_longest_prefix_rule_and_ignores_stopwords() {
        let projs = projects();
        let rules = vec![
            ("alpha/ops".into(), "Core Infra".into()),
            ("alpha".into(), "Alpha App".into()),
        ];
        // Longest prefix wins
        let m = detect_scope_mismatch("alpha/ops/backup", Some("Alpha App"), &projs, &rules);
        assert_eq!(m.as_ref().map(|x| x.0.as_str()), Some("Core Infra"));
        // Matching rule returns None
        assert!(detect_scope_mismatch("alpha/deploy/current", Some("Alpha App"), &projs, &rules).is_none());
        // Stopword segment alone does not trigger mismatch
        assert!(detect_scope_mismatch("service/app/suite", Some("Alpha App"), &projs, &[]).is_none());
        // Dynamic token fallback catches mismatch when no prefix rule matches
        let dyn_m = detect_scope_mismatch("gamma/ui/theme", Some("Beta Service"), &projs, &[]);
        assert_eq!(dyn_m.as_ref().map(|x| x.0.as_str()), Some("Gamma Suite"));
        // Global (None) also gets flagged when a clear owner matches
        let g = detect_scope_mismatch("beta/cache/ttl", None, &projs, &[]);
        assert_eq!(g.as_ref().map(|x| x.0.as_str()), Some("Beta Service"));
    }

    #[test]
    fn versioned_subject_detects_drift_patterns() {
        for flagged in [
            "app/deploy/nomad-v27",
            "app/security/lib-1-22-0",
            "ops/cleanup-20270102",
            "ops/cleanup-2027-01-02",
            "service/release/v1.4.2",
            "service/release/2.1.1",
        ] {
            assert!(has_versioned_subject(flagged), "expected flagged: {flagged}");
        }
        for stable in [
            "app/deploy/current",
            "app/security/lib-version",
            "ops/backup/retention",
            "service/db/config",
        ] {
            assert!(!has_versioned_subject(stable), "expected stable: {stable}");
        }
    }
}
