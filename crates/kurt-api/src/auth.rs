// Agent API-key auth — byte-exact port of api/agent-key-auth.js.
// x-api-key -> sha256 hex digest, matched against regular/admin digest sets.
// AGENT_API_KEY_PROJECTS maps digest -> allowed canonical project names.
use crate::config::{canonical_project_name, Config};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

pub struct AgentAuth {
    regular: HashSet<String>,
    admin: HashSet<String>,
    accepted: HashSet<String>,
    project_scopes: HashMap<String, HashSet<String>>,
    // MD_INDEX_WRITE_API_KEY_SHA256: one sha256 hex digest gating POST /md-index/api/create.
    md_write_digest: Option<String>,
}

pub fn key_digest(key: &str) -> String {
    let mut h = Sha256::new();
    h.update(key.as_bytes());
    hex::encode(h.finalize())
}

fn split_keys(v: &str) -> Vec<String> {
    v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

#[derive(Clone)]
pub struct AgentContext {
    pub digest: String,
    pub is_admin: bool,
    #[allow(dead_code)]
    pub dashboard_session: bool,
}

impl AgentAuth {
    pub fn new(cfg: &Config) -> Result<Self, String> {
        let regular: HashSet<String> = split_keys(&cfg.agent_keys).iter().map(|k| key_digest(k)).collect();
        let admin: HashSet<String> = split_keys(&cfg.admin_keys).iter().map(|k| key_digest(k)).collect();
        let accepted: HashSet<String> = regular.union(&admin).cloned().collect();
        let project_scopes = parse_project_scopes(cfg, &cfg.key_projects_json)?;
        let md_write_digest = {
            let raw = crate::config::env_str("MD_INDEX_WRITE_API_KEY_SHA256").to_lowercase();
            if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                Some(raw)
            } else {
                None
            }
        };
        Ok(AgentAuth { regular: regular.clone(), admin, accepted, project_scopes, md_write_digest })
    }

    // mdIndexGate: an AGENT_ADMIN_API_KEYS key may read+write /md-index.
    pub fn md_admin_key_valid(&self, candidate: &str) -> bool {
        !candidate.is_empty() && self.admin.contains(&key_digest(candidate))
    }
    // scopedMdWriteAuthorized: the dedicated write key gates POST /api/create only.
    pub fn scoped_md_write_valid(&self, candidate: &str) -> bool {
        match &self.md_write_digest {
            Some(d) => !candidate.is_empty() && *d == key_digest(candidate),
            None => false,
        }
    }

    // Returns Ok(ctx) if the key is accepted; Err(()) otherwise (caller -> 401).
    pub fn authenticate(&self, api_key: Option<&str>) -> Result<AgentContext, ()> {
        let digest = match api_key {
            Some(k) if !k.is_empty() => key_digest(k),
            _ => return Err(()),
        };
        if !self.accepted.contains(&digest) {
            return Err(());
        }
        let is_admin = self.admin.contains(&digest);
        Ok(AgentContext { digest, is_admin, dashboard_session: false })
    }

    pub fn can_access_project(&self, cfg: &Config, ctx: &AgentContext, project: &str) -> bool {
        if ctx.is_admin {
            return true;
        }
        let canonical = canonical_project_name(cfg, project);
        if canonical.is_empty() {
            return false;
        }
        self.project_scopes.get(&ctx.digest).map(|s| s.contains(&canonical)).unwrap_or(false)
    }

    // None => admin/no restriction; Some(list) => restricted set.
    pub fn project_names_for(&self, ctx: &AgentContext) -> Option<Vec<String>> {
        if ctx.is_admin {
            return None;
        }
        Some(self.project_scopes.get(&ctx.digest).map(|s| s.iter().cloned().collect()).unwrap_or_default())
    }

    #[allow(dead_code)]
    pub fn regular_count(&self) -> usize {
        self.regular.len()
    }
}

fn parse_project_scopes(cfg: &Config, value: &str) -> Result<HashMap<String, HashSet<String>>, String> {
    if value.is_empty() {
        return Ok(HashMap::new());
    }
    let parsed: serde_json::Value =
        serde_json::from_str(value).map_err(|_| "AGENT_API_KEY_PROJECTS must be valid JSON".to_string())?;
    let obj = parsed.as_object().ok_or("AGENT_API_KEY_PROJECTS must be a JSON object".to_string())?;
    let re = |d: &str| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    let mut scopes = HashMap::new();
    for (digest, projects) in obj {
        let arr = projects.as_array();
        if !re(digest) || arr.is_none() {
            return Err("AGENT_API_KEY_PROJECTS entries must map SHA-256 digests to arrays".to_string());
        }
        let set: HashSet<String> = arr
            .unwrap()
            .iter()
            .filter_map(|p| p.as_str())
            .map(|s| canonical_project_name(cfg, s))
            .filter(|s| !s.is_empty())
            .collect();
        scopes.insert(digest.clone(), set);
    }
    Ok(scopes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn digest_matches_node_sha256_hex() {
        // echo -n 'abc' | sha256sum
        assert_eq!(key_digest("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
