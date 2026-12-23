//! Capture policy delegated to the Fang-proved `fang_kernel`.

use crate::fang_kernel;
use crate::principal::{Kind, Principal, Scope, Status};

pub const MAX_CLAIM_CHARS: usize = 2000;
pub const MAX_EVIDENCE_REF_CHARS: usize = 512;
pub const MAX_SOURCE_REF_CHARS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainError {
    EmptyClaim,
    ClaimTooLong,
    EvidenceRefTooLong,
    SourceRefTooLong,
    ClientMayNotSetStatus,
    ScopeNotAllowed,
    VersionConflict { expected: u32, current: u32 },
    IdempotencyConflict,
}

impl BrainError {
    pub fn code(&self) -> &'static str {
        match self {
            BrainError::EmptyClaim => "BRAIN_EMPTY_CLAIM",
            BrainError::ClaimTooLong => "BRAIN_CLAIM_TOO_LONG",
            BrainError::EvidenceRefTooLong => "BRAIN_EVIDENCE_REF_TOO_LONG",
            BrainError::SourceRefTooLong => "BRAIN_SOURCE_REF_TOO_LONG",
            BrainError::ClientMayNotSetStatus => "BRAIN_STATUS_NOT_CLIENT_SETTABLE",
            BrainError::ScopeNotAllowed => "BRAIN_SCOPE_NOT_ALLOWED",
            BrainError::VersionConflict { .. } => "BRAIN_VERSION_CONFLICT",
            BrainError::IdempotencyConflict => "BRAIN_IDEMPOTENCY_CONFLICT",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureRequest {
    pub kind: Kind,
    pub claim: String,
    pub scope: Option<Scope>,
    pub evidence_ref: Option<String>,
    pub source_ref: Option<String>,
    pub requested_status: Option<Status>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCapture {
    pub kind: Kind,
    pub claim: String,
    pub scope: Scope,
    pub evidence_ref: Option<String>,
    pub source_ref: Option<String>,
    pub status: Status,
}

pub fn validate_capture(
    principal: &Principal,
    request: CaptureRequest,
) -> Result<ValidatedCapture, BrainError> {
    let claim = request.claim.trim().to_string();
    let claim_len = claim.chars().count();
    let (has_status, req_status) = match request.requested_status {
        None => (false, 0),
        Some(s) => (true, s.as_code()),
    };
    let (has_source, source_len) = match request.source_ref.as_deref() {
        None => (false, 0),
        Some(s) => (true, s.chars().count()),
    };
    let (has_evidence, evidence_len) = match request.evidence_ref.as_deref() {
        None => (false, 0),
        Some(e) => (true, e.chars().count()),
    };

    match fang_kernel::validate_capture_request(
        claim_len,
        request.kind.as_code(),
        has_status,
        req_status,
        has_source,
        source_len,
        has_evidence,
        evidence_len,
    ) {
        0 => {}
        1 => return Err(BrainError::EmptyClaim),
        2 => return Err(BrainError::ClaimTooLong),
        4 => return Err(BrainError::ClientMayNotSetStatus),
        5 => return Err(BrainError::SourceRefTooLong),
        6 => return Err(BrainError::EvidenceRefTooLong),
        _ => return Err(BrainError::EmptyClaim),
    }

    let scope = request.scope.unwrap_or_else(|| Scope::Private {
        owner: principal.id.clone(),
    });
    if !principal.may_write(&scope) {
        return Err(BrainError::ScopeNotAllowed);
    }

    let evidence_ref = request
        .evidence_ref
        .as_ref()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty());

    Ok(ValidatedCapture {
        kind: request.kind,
        claim,
        scope,
        evidence_ref,
        source_ref: request
            .source_ref
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        status: Status::Candidate,
    })
}

pub fn promote_verified(evidence_ref: Option<&str>, verifier_ok: bool) -> Status {
    let has_evidence = evidence_ref.map(|e| !e.trim().is_empty()).unwrap_or(false);
    let allowed = fang_kernel::can_promote_status(
        Status::Candidate.as_code(),
        Status::Verified.as_code(),
        verifier_ok && has_evidence,
    );
    if allowed {
        Status::Verified
    } else {
        Status::Candidate
    }
}
