use super::*;

    // -- HMAC-verifikation ---------------------------------------------------

    /// RFC 4231 test case 2: key "Jefe", data "what do ya want for nothing?".
    const RFC4231_SIG: &str = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";

    #[test]
    fn hmac_valid_signature_verifies() {
        assert!(verify_signature(
            "Jefe",
            b"what do ya want for nothing?",
            RFC4231_SIG
        ));
    }

    #[test]
    fn hmac_uppercase_hex_verifies() {
        let upper = RFC4231_SIG.to_uppercase();
        assert!(verify_signature(
            "Jefe",
            b"what do ya want for nothing?",
            &upper
        ));
    }

    #[test]
    fn hmac_wrong_secret_fails() {
        assert!(!verify_signature(
            "NotJefe",
            b"what do ya want for nothing?",
            RFC4231_SIG
        ));
    }

    #[test]
    fn hmac_tampered_body_fails() {
        assert!(!verify_signature(
            "Jefe",
            b"what do ya want for nothing!",
            RFC4231_SIG
        ));
    }

    #[test]
    fn hmac_tampered_signature_fails() {
        let mut sig = RFC4231_SIG.to_string();
        sig.replace_range(0..1, "6");
        assert!(!verify_signature(
            "Jefe",
            b"what do ya want for nothing?",
            &sig
        ));
    }

    #[test]
    fn hmac_missing_or_garbage_signature_fails() {
        assert!(!verify_signature("Jefe", b"body", ""));
        assert!(!verify_signature("Jefe", b"body", "not-hex-at-all"));
        assert!(!verify_signature("Jefe", b"body", "abcd")); // valid hex, wrong length
    }

    // -- organisation boundary ----------------------------------------------

    #[test]
    fn organisation_scope_requires_exact_owner_and_matching_nested_owner() {
        let allowed = "internal";
        let valid = serde_json::json!({
            "repository": {
                "full_name": "internal/kurt-api",
                "owner": { "username": "internal" }
            }
        });
        assert!(repository_in_allowed_org(&valid, allowed));

        for name in [
            "internal-tools/kurt-api",
            "internal/",
            "internal/a/b",
            "other/kurt-api",
        ] {
            let p = serde_json::json!({ "repository": { "full_name": name } });
            assert!(
                !repository_in_allowed_org(&p, allowed),
                "{name} must be rejected"
            );
        }
        let mismatch = serde_json::json!({
            "repository": {
                "full_name": "internal/kurt-api",
                "owner": { "login": "other" }
            }
        });
        assert!(!repository_in_allowed_org(&mismatch, allowed));
    }

    #[test]
    fn delivery_cache_deduplicates_in_flight_and_completed_deliveries() {
        let dedupe = DeliveryDeduper::new(Duration::from_secs(60), 2);
        let now = Instant::now();
        assert_eq!(dedupe.reserve_at("a", now), DeliveryReservation::Reserved);
        assert_eq!(dedupe.reserve_at("a", now), DeliveryReservation::InFlight);
        dedupe.complete("a");
        assert_eq!(dedupe.reserve_at("a", now), DeliveryReservation::Duplicate);
        dedupe.abandon("a"); // completed records cannot be abandoned
        assert_eq!(dedupe.reserve_at("a", now), DeliveryReservation::Duplicate);
    }

    #[test]
    fn delivery_cache_releases_failed_processing_and_fails_closed_when_full() {
        let dedupe = DeliveryDeduper::new(Duration::from_secs(60), 1);
        let now = Instant::now();
        assert_eq!(dedupe.reserve_at("a", now), DeliveryReservation::Reserved);
        assert_eq!(dedupe.reserve_at("b", now), DeliveryReservation::Full);
        dedupe.abandon("a");
        assert_eq!(dedupe.reserve_at("b", now), DeliveryReservation::Reserved);
    }

    #[test]
    fn delivery_cache_expires_old_entries_before_capacity_check() {
        let dedupe = DeliveryDeduper::new(Duration::from_secs(60), 1);
        let now = Instant::now();
        assert_eq!(dedupe.reserve_at("a", now), DeliveryReservation::Reserved);
        assert_eq!(
            dedupe.reserve_at("b", now + Duration::from_secs(61)),
            DeliveryReservation::Reserved
        );
    }

    // -- push-payload-parsing ------------------------------------------------

    /// Realistisk (trimmet) Forgejo-push-payload — feltnavne og struktur som
    /// Forgejo v16 sender dem (Gitea-kompatibelt webhook-format).
    fn push_fixture() -> Value {
        serde_json::from_str(
            r#"{
              "ref": "refs/heads/main",
              "before": "6cd8b8f4a2f2a7108b16354b598b7e969afcfd1d",
              "after": "a13c6f2b9e4d8c7a5b3e1f0d9c8b7a6e5d4c3b2a",
              "compare_url": "https://git.example.com/my-org/demo-repo/compare/6cd8b8f4...a13c6f2b",
              "total_commits": 2,
              "commits": [
                {
                  "id": "9f2c4e6a8b0d2f4e6a8c0b2d4f6e8a0c2e4b6d8f",
                  "message": "docs: opdater driftsnoter",
                  "url": "https://git.example.com/my-org/demo-repo/commit/9f2c4e6a",
                  "author": { "name": "Dev", "email": "dev@example.com", "username": "dev" },
                  "committer": { "name": "Dev", "email": "dev@example.com", "username": "dev" },
                  "added": ["docs/DRIFT.md"],
                  "removed": [],
                  "modified": ["README.md"],
                  "timestamp": "2026-08-30T09:15:00+02:00"
                },
                {
                  "id": "a13c6f2b9e4d8c7a5b3e1f0d9c8b7a6e5d4c3b2a",
                  "message": "fix: nginx-config",
                  "url": "https://git.example.com/my-org/demo-repo/commit/a13c6f2b",
                  "author": { "name": "Dev", "email": "dev@example.com", "username": "dev" },
                  "committer": { "name": "Dev", "email": "dev@example.com", "username": "dev" },
                  "added": [],
                  "removed": ["ops/old.conf"],
                  "modified": ["ops/nginx.conf"],
                  "timestamp": "2026-08-30T09:16:00+02:00"
                }
              ],
              "head_commit": {
                "id": "a13c6f2b9e4d8c7a5b3e1f0d9c8b7a6e5d4c3b2a",
                "message": "fix: nginx-config",
                "added": [],
                "removed": ["ops/old.conf"],
                "modified": ["ops/nginx.conf"]
              },
              "repository": {
                "id": 2,
                "owner": { "id": 3, "login": "my-org", "full_name": "" },
                "name": "demo-repo",
                "full_name": "my-org/demo-repo",
                "private": true,
                "html_url": "https://git.example.com/my-org/demo-repo",
                "default_branch": "main"
              },
              "pusher": { "id": 4, "login": "dev", "full_name": "Dev", "email": "dev@example.com", "username": "dev" },
              "sender": { "id": 4, "login": "dev", "full_name": "Dev", "username": "dev" }
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn push_fixture_parses() {
        let info = parse_push(&push_fixture()).expect("fixture must parse");
        assert_eq!(info.repo, "my-org/demo-repo");
        assert_eq!(info.ref_name, "refs/heads/main");
        assert_eq!(info.branch, "main");
        assert_eq!(info.commit_count, 2);
        assert_eq!(info.head_short, "a13c6f2b9e");
        assert_eq!(info.pusher, "dev");
        assert!(info.touches_md); // commit 1 adds docs/DRIFT.md + modifies README.md
    }

    #[test]
    fn push_statement_and_subject_shape() {
        let info = parse_push(&push_fixture()).unwrap();
        assert_eq!(
            push_statement(&info),
            "Forgejo: my-org/demo-repo modtog push til refs/heads/main (2 commits, head a13c6f2b9e) af dev"
        );
        assert_eq!(
            push_subject(&info),
            "forgejo/my-org/demo-repo/branch/main"
        );
    }

    #[test]
    fn push_missing_required_fields_is_none() {
        assert!(parse_push(&serde_json::json!({})).is_none());
        assert!(parse_push(&serde_json::json!({ "ref": "refs/heads/main" })).is_none());
        assert!(
            parse_push(&serde_json::json!({ "repository": { "full_name": "internal/x" } }))
                .is_none()
        );
    }

    #[test]
    fn push_head_falls_back_to_head_commit() {
        let mut p = push_fixture();
        p.as_object_mut().unwrap().remove("after");
        let info = parse_push(&p).unwrap();
        assert_eq!(info.head_short, "a13c6f2b9e");
    }

    #[test]
    fn push_commit_count_falls_back_to_commits_len() {
        let mut p = push_fixture();
        p.as_object_mut().unwrap().remove("total_commits");
        assert_eq!(parse_push(&p).unwrap().commit_count, 2);
    }

    // -- .md-detektion -------------------------------------------------------

    #[test]
    fn md_detection_covers_added_modified_removed() {
        for key in ["added", "modified", "removed"] {
            let c = serde_json::json!({ key: ["notes/PLAN.md"] });
            assert!(commit_touches_md(&c), "{key} should trigger");
        }
    }

    #[test]
    fn md_detection_is_case_insensitive_and_suffix_anchored() {
        assert!(is_md_path("docs/README.MD"));
        assert!(!is_md_path("src/main.rs"));
        assert!(!is_md_path("markdown.md.bak")); // suffix must be .md
        assert!(!is_md_path("mdfile.txt"));
    }

    #[test]
    fn md_detection_false_without_md_files() {
        let c = serde_json::json!({
            "added": ["src/lib.rs"], "modified": ["Cargo.toml"], "removed": []
        });
        assert!(!commit_touches_md(&c));
        let mut p = push_fixture();
        // strip the .md files from both commits -> no ingest trigger
        p["commits"][0]["added"] = serde_json::json!([]);
        p["commits"][0]["modified"] = serde_json::json!(["src/app.js"]);
        assert!(parse_push(&p).unwrap().touches_md == false);
    }

    // -- laengde-caps mod facts-tabellens CHECK-constraints -------------------

    #[test]
    fn hook_input_truncates_to_facts_check_limits() {
        let long_branch = "b".repeat(400);
        let statement = format!("Forgejo: internal/x modtog push til refs/heads/{long_branch} (1 commits, head abc) af claude");
        let subject = format!("forgejo/internal/x/branch/{long_branch}");
        let input = hook_input(statement, subject);
        assert!(input.statement.chars().count() <= 1000);
        assert_eq!(input.subject.as_ref().unwrap().chars().count(), 200);
        // korte vaerdier er uaendrede
        let short = hook_input("kort".into(), "forgejo/internal/x/pr".into());
        assert_eq!(short.statement, "kort");
        assert_eq!(short.subject.as_deref(), Some("forgejo/internal/x/pr"));
    }

    // -- pull_request / release ----------------------------------------------

    #[test]
    fn merged_pr_parses_and_formats() {
        let p = serde_json::json!({
            "action": "closed",
            "number": 7,
            "pull_request": {
                "number": 7,
                "title": "Tilføj webhook-modul",
                "merged": true,
                "merged_by": { "login": "alice", "username": "alice" },
                "merge_commit_sha": "deadbeefcafebabe0123456789abcdef01234567"
            },
            "repository": { "full_name": "my-org/version-control-candidate" },
            "sender": { "login": "alice" }
        });
        let pr = parse_merged_pr(&p).expect("merged close must parse");
        assert_eq!(
            pr_statement(&pr),
            "Forgejo: PR #7 'Tilføj webhook-modul' merged i my-org/version-control-candidate af alice (commit deadbeefca)"
        );
    }

    #[test]
    fn unmerged_close_and_other_actions_ignored() {
        let mut p = serde_json::json!({
            "action": "closed",
            "pull_request": { "number": 7, "title": "x", "merged": false },
            "repository": { "full_name": "internal/x" }
        });
        assert!(parse_merged_pr(&p).is_none());
        p["action"] = serde_json::json!("opened");
        p["pull_request"]["merged"] = serde_json::json!(true);
        assert!(parse_merged_pr(&p).is_none());
    }

    #[test]
    fn published_release_parses() {
        let p = serde_json::json!({
            "action": "published",
            "release": {
                "tag_name": "v1.2.0",
                "name": "Stabil efterårsudgave",
                "author": { "login": "alice" }
            },
            "repository": { "full_name": "my-org/demo-repo" },
            "sender": { "login": "alice" }
        });
        let rel = parse_published_release(&p).expect("published release must parse");
        assert_eq!(
            release_statement(&rel),
            "Forgejo: release v1.2.0 'Stabil efterårsudgave' publiceret i my-org/demo-repo af alice"
        );
        // andre release-actions ignoreres
        let mut p2 = p.clone();
        p2["action"] = serde_json::json!("deleted");
        assert!(parse_published_release(&p2).is_none());
    }
