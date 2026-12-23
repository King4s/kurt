//! Bounded recall delegated to Fang-proved `fang_kernel::recall_fits_budget`.

use crate::fang_kernel;
use crate::principal::{Principal, Scope, Status};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub claim: String,
    pub status: Status,
    pub scope: Scope,
    pub version: u32,
    pub observed_at: i64,
    pub source_ref: Option<String>,
    pub supersedes_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecallBudget {
    pub max_items: usize,
    pub max_chars: usize,
}

impl Default for RecallBudget {
    fn default() -> Self {
        Self {
            max_items: 8,
            max_chars: 6000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallItem {
    pub id: String,
    pub claim: String,
    pub status: Status,
    pub scope_label: String,
    pub version: u32,
    pub source_ref: Option<String>,
    pub observed_at: i64,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallPage {
    pub items: Vec<RecallItem>,
    pub truncated: bool,
    pub snapshot_version: u32,
}

pub fn select(principal: &Principal, candidates: &[Candidate], budget: RecallBudget) -> RecallPage {
    let mut readable: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.status.is_retrievable() && principal.may_read(&c.scope))
        .collect();

    let snapshot_version = readable.iter().map(|c| c.version).max().unwrap_or(0);

    readable.sort_by(|a, b| {
        a.status
            .rank()
            .cmp(&b.status.rank())
            .then(b.observed_at.cmp(&a.observed_at))
            .then(a.id.cmp(&b.id))
    });

    let mut items = Vec::new();
    let mut chars = 0usize;
    let mut truncated = false;

    for candidate in readable {
        let cost = candidate.claim.chars().count();
        match fang_kernel::recall_fits_budget(
            items.len(),
            chars,
            cost,
            budget.max_items,
            budget.max_chars,
        ) {
            1 => {
                truncated = true;
                break;
            }
            2 => {
                truncated = true;
                continue;
            }
            _ => {
                chars += cost;
                items.push(RecallItem {
                    id: candidate.id.clone(),
                    claim: candidate.claim.clone(),
                    status: candidate.status,
                    scope_label: candidate.scope.label(),
                    version: candidate.version,
                    source_ref: candidate.source_ref.clone(),
                    observed_at: candidate.observed_at,
                    stale: candidate.status == Status::Stale,
                });
            }
        }
    }

    RecallPage {
        items,
        truncated,
        snapshot_version,
    }
}
