//! Idempotent capture delegated to Fang-proved `fang_kernel::resolve_idempotency_action`.

use crate::fang_kernel;
use crate::policy::{BrainError, ValidatedCapture};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturePayload {
    pub claim: String,
    pub kind: crate::principal::Kind,
    pub scope: crate::principal::Scope,
    pub evidence_ref: Option<String>,
    pub source_ref: Option<String>,
}

impl From<&ValidatedCapture> for CapturePayload {
    fn from(v: &ValidatedCapture) -> Self {
        Self {
            claim: v.claim.clone(),
            kind: v.kind,
            scope: v.scope.clone(),
            evidence_ref: v.evidence_ref.clone(),
            source_ref: v.source_ref.clone(),
        }
    }
}

pub fn payload_fingerprint(payload: &CapturePayload) -> String {
    let mut hasher = Sha256::new();
    let kind = match payload.kind {
        crate::principal::Kind::UserDecision => "user_decision",
        crate::principal::Kind::ObservedFact => "observed_fact",
        crate::principal::Kind::Proposal => "proposal",
    };
    for part in [
        kind.to_string(),
        payload.scope.label(),
        payload.claim.clone(),
        payload.evidence_ref.clone().unwrap_or_default(),
        payload.source_ref.clone().unwrap_or_default(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    format!("{:x}", hasher.finalize())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    Pending,
    Applied,
    Conflicted,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub idempotency_key: String,
    pub fingerprint: String,
    pub state: ReceiptState,
    pub item_id: Option<String>,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyOutcome {
    Fresh,
    Replayed(Receipt),
    Conflicted(Receipt),
}

pub fn resolve_idempotency(
    key: &str,
    payload: &CapturePayload,
    existing: Option<&Receipt>,
) -> Result<IdempotencyOutcome, BrainError> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 {
        return Err(BrainError::IdempotencyConflict);
    }
    let fingerprint = payload_fingerprint(payload);
    let matches = existing
        .map(|r| r.fingerprint == fingerprint)
        .unwrap_or(false);
    // Satisfies Fang precondition: trimmed.len() <= 4096.
    match fang_kernel::resolve_idempotency_action(trimmed.as_bytes(), existing.is_some(), matches) {
        0 => Ok(IdempotencyOutcome::Fresh),
        1 => Ok(IdempotencyOutcome::Replayed(
            existing.expect("existing present on replay").clone(),
        )),
        2 => Ok(IdempotencyOutcome::Conflicted(
            existing.expect("existing present on conflict").clone(),
        )),
        _ => Err(BrainError::IdempotencyConflict),
    }
}
