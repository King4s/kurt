// Forgejo-webhook → Kurt-fakta (POST /api/agent/forge-hook).
//
// Auth: HMAC-SHA256 over den RÅ request-body mod X-Forgejo-Signature (hex).
// Secret læses ved boot fra KURT_FORGE_WEBHOOK_SECRET (config.rs); usat =>
// endpointet svarer 503 "not configured". Der er BEVIDST ingen x-api-key-gate:
// Forgejo kan ikke sende agent-nøgler — HMAC-signaturen ER auth'en.
// Sammenligningen er konstant-tid (hmac::Mac::verify_slice / subtle).
// Body-cap: 1 MB (DefaultBodyLimit på ruten i main.rs + eksplicit tjek her).
//
// Events (X-Forgejo-Event):
//   push          → faktum via den interne facts-logik (facts::observe_fact —
//                   direkte kald, ikke HTTP). Rører pushens commits .md-filer,
//                   trigges bagefter en changedOnly-ingest i BAGGRUNDEN med
//                   auto-ingest-mønstret (ingest_lock.try_lock, skip hvis optaget).
//   pull_request  → faktum ved action=closed + merged=true; alt andet ignoreres.
//   release       → faktum ved action=published; alt andet ignoreres.
//   andre         → 200 {"ignored":true}.
//
// Svarkontrakt: valider + persistér faktum SYNKRONT (Forgejo får ok først når
// faktummet står i DB), ingest ASYNKRONT. Fejl i fakta-oprettelsen → 500 med
// logget årsag (Forgejo retryer på 5xx).

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::facts::{self, ObserveInput};
use crate::{err, log_err, AppState};

/// 1 MB — Forgejo-payloads er små; alt større afvises.
pub(crate) const MAX_BODY_BYTES: usize = 1024 * 1024;

// ---- delivery replay protection -------------------------------------------

#[derive(Debug, PartialEq)]
pub(crate) enum DeliveryReservation {
    Reserved,
    Duplicate,
    InFlight,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DeliveryState {
    Processing,
    Completed,
}

#[derive(Clone, Copy)]
struct DeliveryEntry {
    expires_at: Instant,
    state: DeliveryState,
}

/// A bounded TTL cache for Forgejo delivery UUIDs. This deliberately fails
/// closed when full rather than evicting an unexpired key and allowing replay.
/// It protects a running Kurt process; Forgejo's HMAC secret must still remain
/// unique to this hook and be rotated if exposed.
pub(crate) struct DeliveryDeduper {
    entries: Mutex<HashMap<String, DeliveryEntry>>,
    ttl: Duration,
    capacity: usize,
}

impl DeliveryDeduper {
    pub(crate) fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
            capacity,
        }
    }

    fn purge_expired(entries: &mut HashMap<String, DeliveryEntry>, now: Instant) {
        entries.retain(|_, entry| entry.expires_at > now);
    }

    fn reserve_at(&self, delivery_id: &str, now: Instant) -> DeliveryReservation {
        let mut entries = match self.entries.lock() {
            Ok(entries) => entries,
            // A poisoned lock must not disable replay protection.
            Err(_) => return DeliveryReservation::Full,
        };
        Self::purge_expired(&mut entries, now);
        match entries.get(delivery_id).map(|entry| entry.state) {
            Some(DeliveryState::Completed) => DeliveryReservation::Duplicate,
            Some(DeliveryState::Processing) => DeliveryReservation::InFlight,
            None if entries.len() >= self.capacity => DeliveryReservation::Full,
            None => {
                entries.insert(
                    delivery_id.to_string(),
                    DeliveryEntry {
                        expires_at: now + self.ttl,
                        state: DeliveryState::Processing,
                    },
                );
                DeliveryReservation::Reserved
            }
        }
    }

    pub(crate) fn reserve(&self, delivery_id: &str) -> DeliveryReservation {
        self.reserve_at(delivery_id, Instant::now())
    }

    /// Keep a successfully handled delivery for the full replay window.
    pub(crate) fn complete(&self, delivery_id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(delivery_id) {
                entry.state = DeliveryState::Completed;
            }
        }
    }

    /// Release unsuccessful processing so Forgejo's normal retry can execute.
    pub(crate) fn abandon(&self, delivery_id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if matches!(
                entries.get(delivery_id),
                Some(DeliveryEntry {
                    state: DeliveryState::Processing,
                    ..
                })
            ) {
                entries.remove(delivery_id);
            }
        }
    }
}

// ---- HMAC ------------------------------------------------------------------

/// Verificerer X-Forgejo-Signature (hex af HMAC-SHA256 over rå body).
/// Konstant-tid via Mac::verify_slice. Tomt/ugyldigt hex, forkert længde eller
/// forkert signatur => false.
pub(crate) fn verify_signature(secret: &str, body: &[u8], signature_hex: &str) -> bool {
    let sig = match hex::decode(signature_hex.trim()) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let mut mac = match Hmac::<Sha256>::new_from_slice(secret.as_bytes()) {
        Ok(m) => m,
        Err(_) => return false,
    };
    mac.update(body);
    mac.verify_slice(&sig).is_ok()
}

// ---- payload-parsing (rene funktioner, unit-testes nederst) ----------------

fn user_name(v: Option<&Value>) -> String {
    if let Some(u) = v {
        for key in ["login", "username", "full_name"] {
            if let Some(s) = u.get(key).and_then(|x| x.as_str()) {
                if !s.trim().is_empty() {
                    return s.trim().to_string();
                }
            }
        }
    }
    "unknown".to_string()
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(10).collect()
}

pub(crate) fn is_md_path(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".md")
}

/// True hvis commit'ens added/modified/removed nævner mindst én .md-fil.
pub(crate) fn commit_touches_md(commit: &Value) -> bool {
    ["added", "modified", "removed"].iter().any(|key| {
        commit
            .get(*key)
            .and_then(|v| v.as_array())
            .is_some_and(|paths| {
                paths.iter().filter_map(|p| p.as_str()).any(is_md_path)
            })
    })
}

#[derive(Debug, PartialEq)]
pub(crate) struct PushInfo {
    pub repo: String,
    pub ref_name: String,
    pub branch: String,
    pub commit_count: usize,
    pub head_short: String,
    pub pusher: String,
    pub touches_md: bool,
}

/// Parser en Forgejo-push-payload. None = payload mangler de obligatoriske
/// felter (repository.full_name + ref) og kan ikke blive et meningsfuldt faktum.
pub(crate) fn parse_push(payload: &Value) -> Option<PushInfo> {
    let repo = payload
        .get("repository")?
        .get("full_name")?
        .as_str()
        .filter(|s| !s.trim().is_empty())?
        .trim()
        .to_string();
    let ref_name = payload
        .get("ref")?
        .as_str()
        .filter(|s| !s.is_empty())?
        .to_string();
    let branch = ref_name
        .strip_prefix("refs/heads/")
        .or_else(|| ref_name.strip_prefix("refs/tags/"))
        .unwrap_or(&ref_name)
        .to_string();
    let commits = payload.get("commits").and_then(|c| c.as_array());
    let commit_count = payload
        .get("total_commits")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .or_else(|| commits.map(|c| c.len()))
        .unwrap_or(0);
    let head = payload
        .get("after")
        .and_then(|v| v.as_str())
        .or_else(|| {
            payload
                .get("head_commit")
                .and_then(|h| h.get("id"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("");
    let touches_md = commits.is_some_and(|cs| cs.iter().any(commit_touches_md));
    Some(PushInfo {
        repo,
        branch,
        commit_count,
        head_short: short_sha(head),
        pusher: user_name(payload.get("pusher")),
        touches_md,
        ref_name,
    })
}

pub(crate) fn push_statement(p: &PushInfo) -> String {
    format!(
        "Forgejo: {} modtog push til {} ({} commits, head {}) af {}",
        p.repo, p.ref_name, p.commit_count, p.head_short, p.pusher
    )
}

pub(crate) fn push_subject(p: &PushInfo) -> String {
    format!("forgejo/{}/branch/{}", p.repo, p.branch)
}

#[derive(Debug, PartialEq)]
pub(crate) struct MergedPr {
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub merged_by: String,
    pub sha_short: String,
}

/// None = ikke en merged-close (åbnet/lukket-uden-merge/synchronized/…)
/// ELLER en payload uden de nødvendige felter — begge ignoreres af handleren.
pub(crate) fn parse_merged_pr(payload: &Value) -> Option<MergedPr> {
    if payload.get("action").and_then(|a| a.as_str()) != Some("closed") {
        return None;
    }
    let pr = payload.get("pull_request")?;
    if pr.get("merged").and_then(|m| m.as_bool()) != Some(true) {
        return None;
    }
    let repo = payload
        .get("repository")?
        .get("full_name")?
        .as_str()
        .filter(|s| !s.trim().is_empty())?
        .trim()
        .to_string();
    let number = pr
        .get("number")
        .and_then(|n| n.as_i64())
        .or_else(|| payload.get("number").and_then(|n| n.as_i64()))?;
    // Titel trunkeres så statement-grænsen på 1000 tegn i facts.rs aldrig rammes.
    let title: String = pr
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(200)
        .collect();
    let merged_by = if pr.get("merged_by").is_some_and(|v| !v.is_null()) {
        user_name(pr.get("merged_by"))
    } else {
        user_name(payload.get("sender"))
    };
    let sha = pr
        .get("merge_commit_sha")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    Some(MergedPr {
        repo,
        number,
        title,
        merged_by,
        sha_short: short_sha(sha),
    })
}

pub(crate) fn pr_statement(pr: &MergedPr) -> String {
    format!(
        "Forgejo: PR #{} '{}' merged i {} af {} (commit {})",
        pr.number, pr.title, pr.repo, pr.merged_by, pr.sha_short
    )
}

#[derive(Debug, PartialEq)]
pub(crate) struct ReleaseInfo {
    pub repo: String,
    pub tag: String,
    pub name: String,
    pub publisher: String,
}

/// None = ikke action=published, eller payload uden de nødvendige felter.
pub(crate) fn parse_published_release(payload: &Value) -> Option<ReleaseInfo> {
    if payload.get("action").and_then(|a| a.as_str()) != Some("published") {
        return None;
    }
    let rel = payload.get("release")?;
    let repo = payload
        .get("repository")?
        .get("full_name")?
        .as_str()
        .filter(|s| !s.trim().is_empty())?
        .trim()
        .to_string();
    let tag = rel
        .get("tag_name")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if tag.is_empty() {
        return None;
    }
    let name: String = rel
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(200)
        .collect();
    let publisher = if rel.get("author").is_some_and(|v| !v.is_null()) {
        user_name(rel.get("author"))
    } else {
        user_name(payload.get("sender"))
    };
    Some(ReleaseInfo {
        repo,
        tag,
        name,
        publisher,
    })
}

pub(crate) fn release_statement(r: &ReleaseInfo) -> String {
    let display = if r.name.is_empty() {
        r.tag.clone()
    } else {
        r.name.clone()
    };
    format!(
        "Forgejo: release {} '{}' publiceret i {} af {}",
        r.tag, display, r.repo, r.publisher
    )
}

// ---- fakta + ingest --------------------------------------------------------

/// facts-tabellen håndhæver CHECK (char_length(statement) <= 1000, subject
/// <= 200). Payload-felter som ref-/branch-navne er ubegrænsede, så uden cap
/// ville et langt branch-navn give en permanent CHECK-fejl (500 + Forgejo-
/// retry-løkke, faktum tabt). Trunkér i stedet — samme grænser som
/// parse_observe_input håndhæver for HTTP-kaldere.
fn truncate_chars(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        s
    } else {
        s.chars().take(max).collect()
    }
}

fn hook_input(statement: String, subject: String) -> ObserveInput {
    ObserveInput {
        statement: truncate_chars(statement, 1000),
        subject: Some(truncate_chars(subject, 200)),
        project_id: None,
        project_name: None,
        source_path: None,
        verified_against: Some("api:forgejo-webhook".to_string()),
        confidence: None,
        created_by: "forgejo-hook".to_string(),
    }
}

/// Persistér faktum SYNKRONT via den interne facts-logik. Fejl → 500 med
/// logget årsag (Forgejo retryer på 5xx).
async fn persist_fact(
    st: &AppState,
    statement: String,
    subject: String,
) -> Result<Value, Response> {
    let input = hook_input(statement, subject);
    facts::observe_fact(st, &input).await.map_err(|cause| {
        log_err("forge-hook fact", &cause);
        err(StatusCode::INTERNAL_SERVER_ERROR, "fact persistence failed")
    })
}

/// changedOnly-ingest i baggrunden efter et push der rører .md-filer. Samme
/// overlap-guard som auto-ingest (autoingest.rs): try_lock på det delte
/// ingest_lock — kører en anden ingest allerede, SKIPPES (auto-ingest samler
/// ændringen op på næste tick; changed_only gør det billigt).
fn spawn_md_ingest(st: AppState) {
    tokio::spawn(async move {
        match st.ingest_lock.try_lock() {
            Ok(_guard) => {
                let _running = st.ingest_status.begin();
                let res = crate::run_knowledge_ingest(&st, false, true, false, false).await;
                if let Err(e) = &res {
                    log_err("forge-hook ingest", e);
                }
                st.ingest_status.record("forge-hook", &res);
            }
            Err(_) => {
                eprintln!("[kurt-api] forge-hook ingest skipped (another ingest is running)");
            }
        }
    });
}

// ---- handler ---------------------------------------------------------------

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

/// Exact owner/repository parsing prevents a shared or accidentally reused
/// secret from granting another Forgejo organisation write access to Kurt.
fn repository_in_allowed_org(payload: &Value, allowed_org: &str) -> bool {
    let allowed_org = allowed_org.trim();
    if allowed_org.is_empty() {
        return false;
    }
    let repository = match payload.get("repository") {
        Some(v) => v,
        None => return false,
    };
    let full_name = match repository.get("full_name").and_then(|v| v.as_str()) {
        Some(v) => v.trim(),
        None => return false,
    };
    let (owner, _repo) = match full_name.split_once('/') {
        Some(parts) if !parts.0.is_empty() && !parts.1.is_empty() && !parts.1.contains('/') => {
            parts
        }
        _ => return false,
    };
    if !owner.eq_ignore_ascii_case(allowed_org) {
        return false;
    }
    // If Forgejo supplied an owner identity as well, it must agree with the
    // canonical full_name. Accept older payloads that omit the nested owner.
    let nested_owner = repository.get("owner").and_then(|owner| {
        owner
            .get("username")
            .or_else(|| owner.get("login"))
            .and_then(|v| v.as_str())
    });
    nested_owner.is_none_or(|owner| owner.eq_ignore_ascii_case(allowed_org))
}

fn normalized_delivery_id(headers: &HeaderMap) -> Result<String, Response> {
    let raw = header(headers, "x-forgejo-delivery")
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "missing X-Forgejo-Delivery"))?;
    uuid::Uuid::parse_str(raw)
        .map(|id| id.hyphenated().to_string())
        .map_err(|_| err(StatusCode::BAD_REQUEST, "invalid X-Forgejo-Delivery"))
}

fn ignored(event: &str, reason: &str) -> Response {
    Json(json!({ "ignored": true, "event": event, "reason": reason })).into_response()
}

/// POST /api/agent/forge-hook — ingen x-api-key (HMAC er auth'en, se modul-doc).
pub async fn forge_hook(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let secret = &st.cfg.forge_webhook_secret;
    if secret.is_empty() {
        return err(StatusCode::SERVICE_UNAVAILABLE, "not configured");
    }
    if body.len() > MAX_BODY_BYTES {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "body exceeds 1MB limit");
    }
    let signature = match header(&headers, "x-forgejo-signature") {
        Some(s) => s,
        None => return err(StatusCode::UNAUTHORIZED, "missing X-Forgejo-Signature"),
    };
    if !verify_signature(secret, &body, signature) {
        return err(StatusCode::UNAUTHORIZED, "invalid signature");
    }
    let event = match header(&headers, "x-forgejo-event") {
        Some(e) => e.to_string(),
        None => return err(StatusCode::BAD_REQUEST, "missing X-Forgejo-Event"),
    };
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return err(StatusCode::BAD_REQUEST, "invalid JSON body"),
    };
    if !repository_in_allowed_org(&payload, &st.cfg.forge_webhook_org) {
        return err(
            StatusCode::FORBIDDEN,
            "repository is outside the allowed Forgejo organisation",
        );
    }
    let delivery_id = match normalized_delivery_id(&headers) {
        Ok(id) => id,
        Err(response) => return response,
    };
    match st.forge_delivery_dedupe.reserve(&delivery_id) {
        DeliveryReservation::Reserved => {}
        DeliveryReservation::Duplicate => {
            return ignored(&event, "duplicate Forgejo delivery");
        }
        // A 503 tells Forgejo to retry; returning 2xx while the original
        // delivery later fails would otherwise risk silently losing the event.
        DeliveryReservation::InFlight => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Forgejo delivery is already processing",
            );
        }
        DeliveryReservation::Full => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Forgejo delivery cache is full",
            );
        }
    }

    let response = match event.as_str() {
        "push" => match parse_push(&payload) {
            Some(info) => match persist_fact(&st, push_statement(&info), push_subject(&info)).await
            {
                Ok(fact) => {
                    if info.touches_md {
                        spawn_md_ingest(st.clone());
                    }
                    Ok(Json(json!({
                        "ok": true, "event": "push", "fact": fact,
                        "ingest_triggered": info.touches_md
                    }))
                    .into_response())
                }
                Err(response) => Err(response),
            },
            None => Err(err(
                StatusCode::BAD_REQUEST,
                "push payload missing repository/ref",
            )),
        },
        "pull_request" => match parse_merged_pr(&payload) {
            Some(pr) => {
                let subject = format!("forgejo/{}/pr", pr.repo);
                match persist_fact(&st, pr_statement(&pr), subject).await {
                    Ok(fact) => Ok(Json(
                        json!({ "ok": true, "event": "pull_request", "fact": fact }),
                    )
                    .into_response()),
                    Err(r) => Err(r),
                }
            }
            None => Ok(ignored("pull_request", "not a merged close")),
        },
        "release" => match parse_published_release(&payload) {
            Some(rel) => {
                let subject = format!("forgejo/{}/release", rel.repo);
                match persist_fact(&st, release_statement(&rel), subject).await {
                    Ok(fact) => Ok(
                        Json(json!({ "ok": true, "event": "release", "fact": fact }))
                            .into_response(),
                    ),
                    Err(r) => Err(r),
                }
            }
            None => Ok(ignored("release", "not a published release")),
        },
        other => Ok(ignored(other, "unhandled event")),
    };
    match response {
        Ok(response) => {
            st.forge_delivery_dedupe.complete(&delivery_id);
            response
        }
        Err(response) => {
            st.forge_delivery_dedupe.abandon(&delivery_id);
            response
        }
    }
}

// ---- tests -----------------------------------------------------------------

#[cfg(test)]
mod tests;
