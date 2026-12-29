//! Pure domain rules for Kurt as shared agent memory.
//!
//! No I/O, no database, no HTTP: the crate exists so the rules that decide *who may read
//! what*, *what may be called verified*, and *what happens on retry* are backed by the
//! formally verified Fang kernel (`fang_kernel.rs`, generated from `kurt_brain_kernel.fg`)
//! and mounted in `kurt-api` unchanged.

pub mod capture;
#[allow(dead_code, clippy::all)]
pub mod fang_kernel;
pub mod policy;
pub mod principal;
pub mod recall;
pub mod supersession;

pub use capture::{
    payload_fingerprint, resolve_idempotency, CapturePayload, IdempotencyOutcome, Receipt,
    ReceiptState,
};
pub use policy::{
    promote_verified, validate_capture, BrainError, CaptureRequest, ValidatedCapture,
};
pub use principal::{Kind, Principal, Scope, Status};
pub use recall::{select, Candidate, RecallBudget, RecallItem, RecallPage};
pub use supersession::supersede;
