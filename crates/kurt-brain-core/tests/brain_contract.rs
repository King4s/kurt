use kurt_brain_core::{
    payload_fingerprint, promote_verified, resolve_idempotency, select, supersede,
    validate_capture, BrainError, Candidate, CapturePayload, CaptureRequest, IdempotencyOutcome,
    Kind, Principal, RecallBudget, Receipt, ReceiptState, Scope, Status,
};

fn worker() -> Principal {
    Principal::new("worker", ["acme-web", "core-platform"])
}

fn request(claim: &str, kind: Kind) -> CaptureRequest {
    CaptureRequest {
        kind,
        claim: claim.to_string(),
        scope: None,
        evidence_ref: None,
        source_ref: None,
        requested_status: None,
    }
}

#[test]
fn absent_scope_stays_private_to_the_caller() {
    let v = validate_capture(
        &worker(),
        request("Deploy freeze until Monday", Kind::UserDecision),
    )
    .expect("valid");
    assert_eq!(
        v.scope,
        Scope::Private {
            owner: "worker".into()
        }
    );
}

#[test]
fn unreadable_project_scope_is_refused_rather_than_widened() {
    let mut req = request("acme-web uses Postgres", Kind::ObservedFact);
    req.scope = Some(Scope::Project {
        name: "Someone Elses Project".into(),
    });
    assert_eq!(
        validate_capture(&worker(), req).unwrap_err(),
        BrainError::ScopeNotAllowed
    );
}

#[test]
fn blank_claim_is_refused() {
    let err = validate_capture(&worker(), request("   \n ", Kind::Proposal)).unwrap_err();
    assert_eq!(err, BrainError::EmptyClaim);
    assert_eq!(err.code(), "BRAIN_EMPTY_CLAIM");
}

#[test]
fn proposal_with_evidence_stays_candidate() {
    let mut req = request("Kurt should merge the two fact stores", Kind::Proposal);
    req.evidence_ref = Some("doc:infrastructure/kurt.md#facts".into());
    let v = validate_capture(&worker(), req).expect("valid");
    assert_eq!(v.status, Status::Candidate);
}

#[test]
fn client_supplied_evidence_does_not_make_a_capture_verified() {
    let mut req = request("kurt-api listens on 3115", Kind::ObservedFact);
    req.evidence_ref = Some("anything a caller decides to type".into());
    let v = validate_capture(&worker(), req).expect("valid");
    assert_eq!(
        v.status,
        Status::Candidate,
        "an evidence_ref is a client string; it must not mint verified facts"
    );
    assert_eq!(
        v.evidence_ref.as_deref(),
        Some("anything a caller decides to type")
    );
}

#[test]
fn promotion_requires_evidence_and_a_check_the_server_ran() {
    assert_eq!(promote_verified(Some("cmd:true"), true), Status::Verified);
    assert_eq!(promote_verified(Some("cmd:true"), false), Status::Candidate);
    assert_eq!(promote_verified(None, true), Status::Candidate);
    assert_eq!(promote_verified(Some("   "), true), Status::Candidate);
}

#[test]
fn observation_without_evidence_is_only_a_candidate() {
    let v =
        validate_capture(&worker(), request("Kurt runs on app-01", Kind::ObservedFact)).expect("valid");
    assert_eq!(v.status, Status::Candidate);
}

#[test]
fn client_cannot_declare_its_own_statement_verified() {
    let mut req = request("This is definitely true", Kind::ObservedFact);
    req.requested_status = Some(Status::Verified);
    assert_eq!(
        validate_capture(&worker(), req).unwrap_err(),
        BrainError::ClientMayNotSetStatus
    );
}

#[test]
fn whitespace_only_evidence_ref_is_not_evidence() {
    let mut req = request("Something happened", Kind::ObservedFact);
    req.evidence_ref = Some("   ".into());
    let v = validate_capture(&worker(), req).expect("valid");
    assert_eq!(v.status, Status::Candidate);
    assert_eq!(v.evidence_ref, None);
}

#[test]
fn same_key_same_payload_replays_the_original_receipt() {
    let v = validate_capture(
        &worker(),
        request("Deploy freeze until Monday", Kind::UserDecision),
    )
    .unwrap();
    let payload = CapturePayload::from(&v);
    let fingerprint = payload_fingerprint(&payload);
    let receipt = Receipt {
        idempotency_key: "evt-1".into(),
        fingerprint: fingerprint.clone(),
        state: ReceiptState::Applied,
        item_id: Some("fact-42".into()),
        version: 1,
    };
    match resolve_idempotency("evt-1", &payload, Some(&receipt)).unwrap() {
        IdempotencyOutcome::Replayed(r) => assert_eq!(r.item_id.as_deref(), Some("fact-42")),
        other => panic!("expected replay, got {other:?}"),
    }
}

#[test]
fn same_key_different_payload_conflicts_instead_of_overwriting() {
    let first = validate_capture(&worker(), request("A", Kind::Proposal)).unwrap();
    let second = validate_capture(&worker(), request("B", Kind::Proposal)).unwrap();
    let receipt = Receipt {
        idempotency_key: "evt-1".into(),
        fingerprint: payload_fingerprint(&CapturePayload::from(&first)),
        state: ReceiptState::Applied,
        item_id: Some("fact-1".into()),
        version: 1,
    };
    match resolve_idempotency("evt-1", &CapturePayload::from(&second), Some(&receipt)).unwrap() {
        IdempotencyOutcome::Conflicted(r) => assert_eq!(r.item_id.as_deref(), Some("fact-1")),
        other => panic!("expected conflict, got {other:?}"),
    }
}

#[test]
fn first_sight_of_a_key_is_fresh_and_empty_key_is_refused() {
    let v = validate_capture(&worker(), request("X", Kind::Proposal)).unwrap();
    let payload = CapturePayload::from(&v);
    assert_eq!(
        resolve_idempotency("evt-9", &payload, None).unwrap(),
        IdempotencyOutcome::Fresh
    );
    assert!(resolve_idempotency("  ", &payload, None).is_err());
}

#[test]
fn fingerprint_ignores_surrounding_whitespace_in_claim_only_as_normalised() {
    let a = validate_capture(&worker(), request("same claim", Kind::Proposal)).unwrap();
    let b = validate_capture(&worker(), request("  same claim  ", Kind::Proposal)).unwrap();
    assert_eq!(
        payload_fingerprint(&CapturePayload::from(&a)),
        payload_fingerprint(&CapturePayload::from(&b))
    );
}

#[test]
fn supersession_requires_the_version_the_writer_read() {
    assert_eq!(supersede(3, 3).unwrap(), 4);
    assert!(matches!(
        supersede(4, 3).unwrap_err(),
        BrainError::VersionConflict {
            expected: 3,
            current: 4
        }
    ));
}

fn candidate(id: &str, status: Status, scope: Scope, observed_at: i64, claim: &str) -> Candidate {
    Candidate {
        id: id.into(),
        claim: claim.into(),
        status,
        scope,
        version: 1,
        observed_at,
        source_ref: Some(format!("source:{id}")),
        supersedes_id: None,
    }
}

#[test]
fn recall_never_leaks_another_principals_private_fact() {
    let candidates = vec![
        candidate(
            "a",
            Status::Verified,
            Scope::Private {
                owner: "alice".into(),
            },
            100,
            "Alice's secret",
        ),
        candidate(
            "b",
            Status::Verified,
            Scope::Private {
                owner: "worker".into(),
            },
            90,
            "Worker's note",
        ),
    ];
    let page = select(&worker(), &candidates, RecallBudget::default());
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, "b");
    assert!(
        !page.truncated,
        "a denied item must not count as truncation"
    );
}

#[test]
fn recall_never_leaks_an_ungranted_project() {
    let candidates = vec![candidate(
        "p",
        Status::Verified,
        Scope::Project {
            name: "Somebody Elses Project".into(),
        },
        100,
        "their data",
    )];
    assert!(select(&worker(), &candidates, RecallBudget::default())
        .items
        .is_empty());
}

#[test]
fn denied_items_do_not_consume_the_budget() {
    let mut candidates = Vec::new();
    for i in 0..5 {
        candidates.push(candidate(
            &format!("denied-{i}"),
            Status::Verified,
            Scope::Project {
                name: "Not My Project".into(),
            },
            1000 + i,
            "denied",
        ));
    }
    candidates.push(candidate(
        "mine",
        Status::Candidate,
        Scope::Private {
            owner: "worker".into(),
        },
        1,
        "mine",
    ));
    let page = select(
        &worker(),
        &candidates,
        RecallBudget {
            max_items: 1,
            max_chars: 100,
        },
    );
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, "mine");
}

#[test]
fn recall_prefers_verified_then_recency_and_labels_stale() {
    let candidates = vec![
        candidate(
            "old",
            Status::Verified,
            Scope::Private {
                owner: "worker".into(),
            },
            10,
            "older verified",
        ),
        candidate(
            "new",
            Status::Verified,
            Scope::Private {
                owner: "worker".into(),
            },
            20,
            "newer verified",
        ),
        candidate(
            "stale",
            Status::Stale,
            Scope::Private {
                owner: "worker".into(),
            },
            99,
            "stale but recent",
        ),
        candidate(
            "cand",
            Status::Candidate,
            Scope::Private {
                owner: "worker".into(),
            },
            50,
            "candidate",
        ),
    ];
    let page = select(&worker(), &candidates, RecallBudget::default());
    let order: Vec<&str> = page.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(order, vec!["new", "old", "cand", "stale"]);
    assert!(page.items[3].stale);
}

#[test]
fn superseded_and_rejected_facts_are_not_retrievable() {
    let candidates = vec![
        candidate(
            "s",
            Status::Superseded,
            Scope::Private {
                owner: "worker".into(),
            },
            10,
            "gone",
        ),
        candidate(
            "r",
            Status::Rejected,
            Scope::Private {
                owner: "worker".into(),
            },
            10,
            "bad",
        ),
    ];
    assert!(select(&worker(), &candidates, RecallBudget::default())
        .items
        .is_empty());
}

#[test]
fn budget_is_respected_and_truncation_is_reported() {
    let candidates: Vec<Candidate> = (0..5)
        .map(|i| {
            candidate(
                &format!("c{i}"),
                Status::Verified,
                Scope::Private {
                    owner: "worker".into(),
                },
                100 - i,
                "12345",
            )
        })
        .collect();
    let page = select(
        &worker(),
        &candidates,
        RecallBudget {
            max_items: 2,
            max_chars: 100,
        },
    );
    assert_eq!(page.items.len(), 2);
    assert!(page.truncated);

    let page = select(
        &worker(),
        &candidates,
        RecallBudget {
            max_items: 10,
            max_chars: 12,
        },
    );
    assert_eq!(page.items.len(), 2, "max_chars must cut the page");
    assert!(page.truncated);
}

#[test]
fn snapshot_version_ignores_unreadable_candidates() {
    let candidates = [
        candidate(
            "denied",
            Status::Verified,
            Scope::Project {
                name: "Other".into(),
            },
            1,
            "x",
        ),
        candidate(
            "mine",
            Status::Candidate,
            Scope::Private {
                owner: "worker".into(),
            },
            1,
            "y",
        ),
    ];
    let mut mine = candidates[1].clone();
    mine.version = 2;
    let page = select(
        &worker(),
        &[candidates[0].clone(), mine],
        RecallBudget::default(),
    );
    assert_eq!(page.snapshot_version, 2);
}

#[test]
fn admin_reads_every_project_but_not_another_principals_private_row() {
    let admin = Principal::admin("curator");
    let candidates = vec![
        candidate(
            "private",
            Status::Verified,
            Scope::Private {
                owner: "alice".into(),
            },
            1,
            "alice's private note",
        ),
        candidate(
            "project",
            Status::Verified,
            Scope::Project {
                name: "anything".into(),
            },
            2,
            "project knowledge",
        ),
    ];
    let page = select(&admin, &candidates, RecallBudget::default());
    let ids: Vec<&str> = page.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["project"],
        "admin must not read another principal's private rows"
    );
    assert!(admin.may_write(&Scope::Project {
        name: "anything".into()
    }));
}
