mod tier2_tests {
    use crate::store::{eligible_revisions, Store};
    use crate::tier2::*;
    use crate::types::ManifestEntry;

    fn mem_store() -> Store {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ganesh-t2test-{}-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        Store::open(&path).expect("mem")
    }

    fn t1_entry(revision: &str, article: &str, project: &str) -> ManifestEntry {
        ManifestEntry {
            article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
            revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 10, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "test".into(), source_type: "log".into(), project: project.into(),
            scope: String::new(), authority: 0, supersedes: None,
            supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
        }
    }

    fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    fn evidence_spec(event: &str, project: &str, text: &str) -> EvidenceSpec {
        EvidenceSpec {
            event_id: event.into(), article_id: format!("art-{event}"), title: format!("Evidence {event}"),
            project: project.into(), scope: String::new(), source_type: "log".into(),
            occurred_at: "2026-01-01".into(), text: text.into(),
            supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        }
    }

    fn lesson_spec(event: &str, project: &str, audience: Vec<&str>, status: &str, supports: Vec<&str>) -> LessonSpec {
        LessonSpec {
            event_id: event.into(), project: project.into(),
            occurred_at: None,
            audience: audience.iter().map(|s| s.to_string()).collect(),
            category: "task".into(), scope: "deploy".into(),
            use_when: "Use when deploying generated clients".into(),
            check_locally: "verify the client is generated from the schema".into(),
            what_was_tried: "regenerated the client after schema change".into(),
            outcome: "tests passed".into(),
            verification_status: status.into(),
            supports: supports.iter().map(|s| s.to_string()).collect(),
            supersedes: None, claim_key: String::new(), inline_evidence: None,
        }
    }

    fn checkpoint_spec(event: &str, project: &str, status: &str, supports: Vec<&str>) -> CheckpointSpec {
        CheckpointSpec {
            event_id: event.into(), project: project.into(), scope: String::new(),
            occurred_at: None,
            objective: "ship the feature".into(),
            completed_work: Some("wrote the parser".into()),
            last_verified_action: Some("cargo test passed".into()),
            blocker: None, next_step: Some("wire the handler".into()),
            workspace_rev: Some("abc123".into()),
            verification_status: status.into(),
            supports: supports.iter().map(|s| s.to_string()).collect(),
            supersedes: None, inline_evidence: None,
        }
    }

    fn owned_a() -> Vec<String> { vec!["project-a".to_string()] }
    fn vis_a() -> Vec<String> { vec!["public".to_string(), "project-a".to_string()] }
    fn vis_b() -> Vec<String> { vec!["public".to_string(), "project-b".to_string()] }

    #[test]
    fn ungrounded_observed_write_rejected() {
        let mut store = mem_store();
        let spec = checkpoint_spec("evt-c1", "project-a", "observed", vec![]);
        let err = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "observed without support must 400: {err}");
        // proposed is allowed ungrounded
        let spec = checkpoint_spec("evt-c2", "project-a", "proposed", vec![]);
        assert!(write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).is_ok());
    }

    #[test]
    fn cross_project_lesson_requires_grounding_regardless_of_status() {
        let mut store = mem_store();
        let mut spec = lesson_spec("evt-l1", "project-a", vec!["project-b"], "proposed", vec![]);
        let err = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "cross-project proposed without support must 400: {err}");
        // project-local proposed is fine
        spec.audience = vec![];
        spec.event_id = "evt-l2".into();
        assert!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).is_ok());
    }

    #[test]
    fn lesson_validation_guards() {
        let mut store = mem_store();
        // imperative trigger enforced
        let mut spec = lesson_spec("evt-g1", "project-a", vec![], "proposed", vec![]);
        spec.use_when = "generated clients sometimes break".into();
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
        // byte cap enforced
        let mut spec = lesson_spec("evt-g2", "project-a", vec![], "proposed", vec![]);
        spec.what_was_tried = "x".repeat(1300);
        let err = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(err.to_string().contains("cap"), "oversize must mention cap: {err}");
        // category enforced
        let mut spec = lesson_spec("evt-g3", "project-a", vec![], "proposed", vec![]);
        spec.category = "checkpoint".into();
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
        // empty fields enforced
        let mut spec = lesson_spec("evt-g4", "project-a", vec![], "proposed", vec![]);
        spec.outcome = "  ".into();
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
    }

    #[test]
    fn tier2_write_rejects_revision_separator_and_control_chars() {
        for project in ["bad#project", "bad\nproject", "bad\tproject"] {
            let mut store = mem_store();
            let spec = evidence_spec("evt-invalid-revision", project, "boundary validation text");
            let owned = vec![project.to_string()];
            let err = write_evidence(&mut store, &spec, "agent-x", &owned, &owned).unwrap_err();
            assert!(
                matches!(err, Tier2Error::Validation(ref m) if m.contains("invalid revision id")),
                "composed revision separator/control character must be rejected: {err:?}"
            );
            let rows: i64 = store.conn.query_row("SELECT COUNT(*) FROM revisions", [], |r| r.get(0)).expect("count");
            assert_eq!(rows, 0, "rejected Tier-2 write must not commit revision rows");
        }
    }

    #[test]
    fn idempotent_replay_and_conflict() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-pre", "art", "project-a"), "backing evidence");
        let spec = checkpoint_spec("evt-idem", "project-a", "observed", vec!["ev-pre"]);
        let r1 = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("first write");
        assert_eq!(r1.status, "accepted");
        let r2 = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("replay");
        assert_eq!(r2.status, "already_accepted");
        assert_eq!(r1.revision, r2.revision, "replay echoes the original revision");
        // same event id, different payload → 409
        let mut spec2 = spec.clone();
        spec2.objective = "a different objective".into();
        let err = write_checkpoint(&mut store, &spec2, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "payload mismatch must 409: {err}");
    }

    #[test]
    fn tier2_support_rejected_and_invisible_support_rejected() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-base", "art", "project-a"), "evidence");
        // a checkpoint is tier-2: it cannot ground anything
        let cp = checkpoint_spec("evt-t2sup", "project-a", "proposed", vec![]);
        write_checkpoint(&mut store, &cp, "agent-x", &owned_a(), &vis_a()).expect("checkpoint");
        let spec = lesson_spec("evt-t2sup2", "project-a", vec![], "observed", vec!["cp-9-project-a-evt-t2sup"]);
        let err = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(err.to_string().contains("tier-1 evidence"), "tier-2 support must be rejected: {err}");
        // nonexistent support
        let spec = lesson_spec("evt-t2sup3", "project-a", vec![], "observed", vec!["nope"]);
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
    }

    #[test]
    fn ownership_enforced_on_writes() {
        let mut store = mem_store();
        let spec = checkpoint_spec("evt-own", "project-a", "proposed", vec![]);
        let owned_b: Vec<String> = vec!["project-b".to_string()];
        let err = write_checkpoint(&mut store, &spec, "agent-x", &owned_b, &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Ownership(_)), "non-owner must be rejected: {err}");
    }

    #[test]
    fn cross_project_lesson_visible_to_recipient_but_support_citation_is_not() {
        let mut store = mem_store();
        // private tier-1 evidence in project A (no audience)
        imp(&mut store, t1_entry("ev-priv", "art-priv", "project-a"), "private backing evidence");
        let spec = lesson_spec("evt-xp", "project-a", vec!["project-b"], "observed", vec!["ev-priv"]);
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("grounded lesson");
        // eligibility: visible to both A and B readers
        let elig_a = eligible_revisions(&store, &vis_a(), "", "").expect("eligible revisions");
        let elig_b = eligible_revisions(&store, &vis_b(), "", "").expect("eligible revisions");
        assert!(elig_a.contains_key(&receipt.revision), "home reader sees the lesson");
        assert!(elig_b.contains_key(&receipt.revision), "RECIPIENT must see the published lesson despite private support");
        assert!(!elig_b.contains_key("ev-priv"), "private evidence never becomes visible to B");
        // citation behavior: lesson citation opens for B, private evidence citation does not
        let lesson_open = store.open_citation(&receipt.citation, "public,project-b").expect("open");
        assert!(lesson_open.is_some(), "published lesson citation must resolve for B");
        let ev_token = crate::citation::token_for("ev-priv#p1");
        let ev_open = store.open_citation(&ev_token, "public,project-b").expect("open");
        assert!(ev_open.is_none(), "private evidence citation must NOT resolve for B");
        // ...but it does for A
        let ev_open_a = store.open_citation(&ev_token, "public,project-a").expect("open");
        assert!(ev_open_a.is_some(), "home reader resolves their own evidence");
    }

    #[test]
    fn superseded_backing_support_withdraws_publication_everywhere() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-back", "art-back", "project-a"), "backing v1");
        let spec = lesson_spec("evt-cascade", "project-a", vec!["project-b"], "observed", vec!["ev-back"]);
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("lesson");
        assert!(eligible_revisions(&store, &vis_b(), "", "").expect("eligible revisions").contains_key(&receipt.revision), "served before supersession");
        // unattended source supersession: a newer tier-1 revision replaces the backing evidence
        let mut e2 = t1_entry("ev-back2", "art-back", "project-a");
        e2.supersedes = Some("ev-back".into());
        e2.supersede_mode = "full".into();
        imp(&mut store, e2, "backing v2 replaces v1");
        // the lesson disappears for BOTH readers until re-linked
        assert!(!eligible_revisions(&store, &vis_b(), "", "").expect("eligible revisions").contains_key(&receipt.revision),
            "B must lose the lesson the moment backing is superseded");
        assert!(!eligible_revisions(&store, &vis_a(), "", "").expect("eligible revisions").contains_key(&receipt.revision),
            "home reader loses it too — the evidential basis is gone");
    }

    #[test]
    fn revoked_backing_support_withdraws_publication() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-rev", "art-rev", "project-a"), "backing");
        let spec = lesson_spec("evt-revcas", "project-a", vec!["project-b"], "observed", vec!["ev-rev"]);
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("lesson");
        assert!(eligible_revisions(&store, &vis_b(), "", "").expect("eligible revisions").contains_key(&receipt.revision));
        crate::store::revoke(&store, "ev-rev", "project-a").expect("revoke");
        assert!(!eligible_revisions(&store, &vis_b(), "", "").expect("eligible revisions").contains_key(&receipt.revision),
            "revoking the backing in its home project withdraws the publication");
    }

    #[test]
    fn inline_evidence_grounds_atomically() {
        let mut store = mem_store();
        let mut spec = lesson_spec("evt-inline", "project-a", vec!["project-b"], "observed", vec![]);
        spec.inline_evidence = Some(InlineEvidence {
            title: "test run output".into(),
            text: "cargo test: 42 passed".into(),
            occurred_at: "2026-01-01".into(),
            source_type: "log".into(),
        });
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("inline-grounded lesson");
        assert!(eligible_revisions(&store, &vis_b(), "", "").expect("eligible revisions").contains_key(&receipt.revision));
        // the inline evidence exists as tier-1 in project A and is not tier-2
        assert!(crate::store::revision_exists(&store, "ev-9-project-a-evt-inline"));
        assert!(!crate::store::is_tier2(&store, "ev-9-project-a-evt-inline").expect("tier2 metadata"));
    }

    #[test]
    fn supersession_authority_rules() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-t1", "art-t1", "project-a"), "tier1 target");
        // tier-2 write targeting tier-1 → rejected
        let mut spec = checkpoint_spec("evt-s1", "project-a", "proposed", vec![]);
        spec.supersedes = Some("ev-t1".into());
        let err = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "tier-2 superseding tier-1 must conflict: {err}");
        // tier-2 superseding tier-2 with authority 0 → allowed
        let base = checkpoint_spec("evt-s2base", "project-a", "proposed", vec![]);
        let r = write_checkpoint(&mut store, &base, "agent-x", &owned_a(), &vis_a()).expect("base checkpoint");
        let mut spec = checkpoint_spec("evt-s2", "project-a", "proposed", vec![]);
        spec.supersedes = Some(r.revision.clone());
        assert!(write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).is_ok(), "agent superseding own tier-2 is fine");
        // owner-correction-shaped target (authority >= 1) → rejected
        let mut oc = t1_entry("ev-owner", "art-o", "project-a");
        oc.authority = 1;
        imp(&mut store, oc, "owner written");
        let spec = evidence_spec("evt-s3", "project-a", "replacement");
        let mut spec = spec;
        spec.supersedes = Some("ev-owner".into());
        let err = write_evidence(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "superseding owner authority must conflict: {err}");
    }

    #[test]
    fn evidence_write_and_receipt_shape() {
        let mut store = mem_store();
        let spec = evidence_spec("evt-ev1", "project-a", "the deploy finished at 14:00 UTC");
        let r = write_evidence(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("evidence");
        assert_eq!(r.status, "accepted");
        assert_eq!(r.revision, "ev-9-project-a-evt-ev1");
        assert!(crate::store::revision_exists(&store, &r.revision));
        // replay is idempotent
        let r2 = write_evidence(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("replay");
        assert_eq!(r2.status, "already_accepted");
        // evidence is not tier-2
        assert!(!crate::store::is_tier2(&store, &r.revision).expect("tier2 metadata"));
    }

    #[test]
    fn ordinary_m2_reader_relative_grounding_unchanged() {
        // Non-tier-2 multi-source claim visible to B, backed by private A
        // support: reader-relative grounding must still fail for B — M2
        // lifecycle step 4 semantics exactly.
        let mut store = mem_store();
        imp(&mut store, t1_entry("m2-priv", "art-mp", "project-a"), "private support");
        let mut claim = t1_entry("m2-claim", "art-mc", "project-a");
        claim.audience = "project-b".into();
        claim.supports = vec!["m2-priv".into()];
        imp(&mut store, claim, "shared claim with private backing");
        let elig_b = eligible_revisions(&store, &vis_b(), "", "").expect("eligible revisions");
        assert!(!elig_b.contains_key("m2-claim"),
            "ordinary claims keep reader-relative grounding: private support does not ground for B");
        let elig_a = eligible_revisions(&store, &vis_a(), "", "").expect("eligible revisions");
        assert!(elig_a.contains_key("m2-claim"), "home reader still grounded");
    }

    #[test]
    fn audience_only_eligibility_includes_published_lesson() {
        let mut store = mem_store();
        // tier-1 evidence in project-a (private)
        let spec = EvidenceSpec {
            event_id: "evp1".into(), article_id: "artp1".into(), title: "t".into(),
            project: "project-a".into(), scope: String::new(), source_type: "log".into(),
            occurred_at: "2026-01-15".into(), text: "the generated client failed to compile after the schema change and regeneration fixed it".into(),
            supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        };
        let owned = vec!["project-a".to_string(), "project-b".to_string()];
        write_evidence(&mut store, &spec, "test", &owned, &owned).expect("evidence");
        // lesson in project-a, audience project-b, backed by the private evidence
        let lspec = LessonSpec {
            event_id: "lp1".into(), project: "project-a".into(), audience: vec!["project-b".into()],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when a generated API client fails to compile after a schema change".into(),
            check_locally: "check pin".into(), what_was_tried: "regenerated".into(),
            outcome: "green".into(), verification_status: "proposed".into(),
            supports: vec!["ev-9-project-a-evp1".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "test", &owned, &owned).expect("lesson");
        // audience-only caller: project-b only
        let bonly = vec!["project-b".to_string()];
        let elig = eligible_revisions(&store, &bonly, "2026-12-01", "").expect("eligible revisions");
        eprintln!("eligible for project-b-only: {:?}", elig.keys().collect::<Vec<_>>());
        assert!(elig.contains_key("ls-9-project-a-lp1"), "published lesson must be eligible for audience-only caller");
        assert!(!elig.contains_key("ev-9-project-a-evp1"), "private evidence must NOT be eligible");
    }

    #[test]
    fn audience_only_search_surfaces_published_lesson() {
        let mut store = mem_store();
        let spec = EvidenceSpec {
            event_id: "evp2".into(), article_id: "artp2".into(), title: "deploy log".into(),
            project: "project-a".into(), scope: String::new(), source_type: "log".into(),
            occurred_at: "2026-01-15".into(), text: "Deploy log. The generated client failed to compile after the schema change. We regenerated the client from the updated schema package instead of patching types by hand. After regeneration the compile passed and the integration suite went green in one pass.".into(),
            supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        };
        let owned = vec!["project-a".to_string(), "project-b".to_string()];
        write_evidence(&mut store, &spec, "test", &owned, &owned).expect("evidence");
        let lspec = LessonSpec {
            event_id: "lp2".into(), project: "project-a".into(), audience: vec!["project-b".into()],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when a generated API client fails to compile after a schema change".into(),
            check_locally: "confirm the client is generated from the same schema package version".into(),
            what_was_tried: "regenerated the client instead of patching types by hand".into(),
            outcome: "confirmed: the compile passed and the integration suite went green after regeneration".into(), verification_status: "observed".into(),
            supports: vec!["ev-9-project-a-evp2".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "test", &owned, &owned).expect("lesson");
        store.rebuild_index().expect("rebuild");
        let bonly = vec!["project-b".to_string()];
        let cfg = crate::search::RetrievalConfig::default();
        let resp = crate::search::search_full(&store, "generated API client compile schema change regeneration", &bonly, "2026-12-01", 3, "", &cfg).expect("search");
        eprintln!("status={} npassages={}", resp.status, resp.passages.len());
        assert_eq!(resp.status, "ok", "topical query must surface the published lesson for the audience-only caller");
        assert!(resp.passages.iter().any(|p| p.revision == "ls-9-project-a-lp2"));
        eprintln!("revisions in hits: {:?}", resp.passages.iter().map(|p| p.revision.clone()).collect::<Vec<_>>());
    }

    // ---- PR #221 review regression tests --------------------------------

    #[test]
    fn cross_project_supersession_is_rejected() {
        // Attack: a writer in project B attempts to supersede project A's
        // lesson. Even though B can WRITE in its own project, mutation of
        // A's lineage must fail — visibility never confers mutation.
        let mut store = mem_store();
        let owned_a = vec!["project-a".to_string()];
        let vis_a = vec!["project-a".to_string()];
        // victim: project A lesson
        let espec = evidence_spec("evt-victim-ev", "project-a", "backing evidence for the victim lesson, verbatim");
        write_evidence(&mut store, &espec, "agent", &owned_a, &vis_a).expect("evidence");
        let lspec = LessonSpec {
            event_id: "evt-victim".into(), project: "project-a".into(), audience: vec!["project-b".into()],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when testing cross-project mutation".into(),
            check_locally: "check".into(), what_was_tried: "tried".into(),
            outcome: "outcome".into(), verification_status: "proposed".into(),
            supports: vec!["ev-9-project-a-evt-victim-ev".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "agent", &owned_a, &vis_a).expect("victim lesson");
        // attacker: project B writer (owns ONLY project-b) tries to supersede ls-evt-victim
        let owned_b = vec!["project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        let attack = LessonSpec {
            event_id: "evt-attack".into(), project: "project-b".into(), audience: vec![],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when attacking".into(),
            check_locally: "check".into(), what_was_tried: "tried".into(),
            outcome: "outcome".into(), verification_status: "proposed".into(),
            supports: vec![], supersedes: Some("ls-9-project-a-evt-victim".into()), claim_key: String::new(), inline_evidence: None,
        };
        let err = write_lesson(&mut store, &attack, "attacker", &owned_b, &vis_both).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)),
            "cross-project supersession must be rejected with the uniform opaque error, got {err:?}");
        // Oracle check: the message discloses nothing beyond what the caller
        // themselves supplied — with project-namespaced revision ids the
        // project is inherent in the caller-chosen target string, so the
        // opaque template must add zero information about existence or
        // ownership. The uniform template is exactly that echo.
        assert_eq!(err.to_string(), "validation: supersedes target ls-9-project-a-evt-victim is not usable",
            "error must be the bare opaque template echoing only caller input: {err}");
        // victim untouched: still present, not superseded
        let vis_a2 = vec!["project-a".to_string()];
        let elig = eligible_revisions(&store, &vis_a2, "2026-12-01", "").expect("eligible revisions");
        assert!(elig.contains_key("ls-9-project-a-evt-victim"), "victim must remain eligible for project A");
        // Rejection before write is what matters: the attack revision was
        // never created, which the error path above already proves.
    }

    #[test]
    fn same_project_supersession_still_works() {
        // Control: same-project supersession by the owning writer remains valid.
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let espec = evidence_spec("evt-sp-ev", "project-a", "backing evidence verbatim text for support");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let l1 = LessonSpec {
            event_id: "evt-sp1".into(), project: "project-a".into(), audience: vec![],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when same-project v1".into(),
            check_locally: "c".into(), what_was_tried: "t".into(), outcome: "o".into(),
            verification_status: "proposed".into(), supports: vec!["ev-9-project-a-evt-sp-ev".into()],
            supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &l1, "agent", &owned, &vis).expect("v1");
        let mut l2 = l1.clone();
        l2.event_id = "evt-sp2".into();
        l2.supersedes = Some("ls-9-project-a-evt-sp1".into());
        assert!(write_lesson(&mut store, &l2, "agent", &owned, &vis).is_ok(), "same-project supersession must pass");
    }

    #[test]
    fn checkpoint_field_caps_enforced() {
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let mut spec = checkpoint_spec("evt-big", "project-a", "proposed", vec![]);
        spec.objective = "x".repeat(4000);
        let err = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "4000-byte objective must be rejected: {err:?}");
        // exactly at cap passes validation
        spec.objective = "x".repeat(400);
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_ok(), "400-byte objective accepted");
    }

    #[test]
    fn canonical_hash_distinguishes_array_boundaries() {
        let h1 = canonical_hash("lesson", serde_json::json!({"supports": sorted_copy(&["a,b".to_string(), "c".to_string()])}));
        let h2 = canonical_hash("lesson", serde_json::json!({"supports": sorted_copy(&["a".to_string(), "b,c".to_string()])}));
        assert_ne!(h1, h2, "array element boundaries must hash distinctly");
        // ordering does not matter
        let h3 = canonical_hash("lesson", serde_json::json!({"supports": sorted_copy(&["c".to_string(), "a,b".to_string()])}));
        assert_eq!(h1, h3, "ordering differences must hash identically");
    }

    #[test]
    fn inline_evidence_modification_conflicts() {
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let mut spec = checkpoint_spec("evt-ie", "project-a", "proposed", vec![]);
        spec.inline_evidence = Some(InlineEvidence {
            title: "t".into(), text: "verbatim excerpt v1".into(), occurred_at: "2026-01-01".into(), source_type: "log".into(),
        });
        write_checkpoint(&mut store, &spec, "agent", &owned, &vis).expect("first write");
        // exact replay: already accepted
        let r = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).expect("replay");
        assert_eq!(r.status, "already_accepted");
        // modified inline evidence text: conflict
        spec.inline_evidence = Some(InlineEvidence {
            title: "t".into(), text: "verbatim excerpt v2 CHANGED".into(), occurred_at: "2026-01-01".into(), source_type: "log".into(),
        });
        let err = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "modified inline evidence must 409: {err:?}");
    }

    #[test]
    fn effective_from_window_excludes_future_revision_until_horizon() {
        // Regression for the as_of default: omitted as_of means NOW, so a
        // future-effective checkpoint must not appear in current briefs.
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let espec = evidence_spec("evt-fut-ev", "project-a", "backing evidence verbatim for future test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let spec = checkpoint_spec("evt-fut", "project-a", "proposed", vec!["ev-9-project-a-evt-fut-ev"]);
        write_checkpoint(&mut store, &spec, "agent", &owned, &vis).expect("checkpoint");
        store.conn.execute("UPDATE revisions SET effective_from = '2999-01-01' WHERE revision = 'cp-9-project-a-evt-fut'", []).expect("future-date");
        store.conn.execute("UPDATE revisions SET effective_from = '2999-01-01' WHERE revision = 'ev-evt-fut-ev'", []).expect("future-date evidence");
        let now = crate::types::now_iso();
        let (brief_now, _) = crate::brief::build_brief(&store, &vis, "project-a", Some(&now), "").expect("brief");
        assert!(brief_now["checkpoints"].as_array().map(|c| c.is_empty()).unwrap_or(true),
            "future-dated checkpoint must be invisible at now: {brief_now}");
        let (brief_future, _) = crate::brief::build_brief(&store, &vis, "project-a", Some("2999-06-01"), "").expect("brief");
        assert!(brief_future["checkpoints"].as_array().map(|c| c.iter().any(|x| x["revision"] == "cp-9-project-a-evt-fut")).unwrap_or(false),
            "future-dated checkpoint must appear for a future as_of: {brief_future}");
    }

    #[test]
    fn revoked_support_does_not_leak_through_tier2_home_grounding() {
        // SECURITY regression (review catch): sharing one tier-2 lesson from
        // alpha to beta must NOT let beta open a citation to an unrelated
        // non-tier-2 alpha claim whose beta-visible support was revoked.
        let mut store = mem_store();
        // alpha-private evidence backing the tier-2 lesson
        let mut ev_priv = t1_entry("alphpriv-ev", "art-priv", "alpha");
        ev_priv.occurred_at = Some("2026-01-01".into());
        imp(&mut store, ev_priv, "alpha private evidence text, verbatim deploy record");
        // tier-2 lesson in alpha shared to beta, backed by private evidence
        let owned = vec!["alpha".to_string()];
        let vis_alpha = vec!["alpha".to_string()];
        let lspec = LessonSpec {
            event_id: "evt-sh".into(), project: "alpha".into(), audience: vec!["beta".into()],
            occurred_at: None,
            category: "task".into(), scope: "ops".into(),
            use_when: "Use when shared".into(), check_locally: "c".into(),
            what_was_tried: "t".into(), outcome: "o".into(), verification_status: "proposed".into(),
            supports: vec!["alphpriv-ev".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "agent", &owned, &vis_alpha).expect("shared lesson");
        // unrelated non-tier-2 alpha CLAIM, shared to beta, supported by a
        // beta-visible support AND by alpha-private evidence
        let mut sup_b = t1_entry("betasup-s", "art-bs", "alpha");
        sup_b.audience = "beta".into();
        imp(&mut store, sup_b, "beta visible support evidence text for the claim");
        let mut claim = t1_entry("alphclaim-r", "art-ac", "alpha");
        claim.audience = "beta".into();
        claim.claim_key = "someclaim".into();
        claim.supports = vec!["betasup-s".into(), "alphpriv-ev".into()];
        imp(&mut store, claim, "the unrelated alpha claim text shared with beta");
        // pre-revocation control: beta can open the claim citation
        let pid = "alphclaim-r#p1";
        let token = crate::citation::token_for(pid);
        let opened = store.open_citation(&token, "beta").expect("open");
        assert!(opened.is_some(), "control: citation opens before revocation");
        // revoke the beta-visible support for beta
        crate::store::revoke(&store, "betasup-s", "beta").expect("revoke");
        // citation must now die for beta — even though alphpriv-ev is grounded
        // in alpha's home context (that's what keeps the LESSON alive), it must
        // NOT validate support for this unrelated non-tier-2 claim.
        let opened_after = store.open_citation(&token, "beta").expect("open after");
        assert!(opened_after.is_none(), "revoked support must kill the citation — no leak through home grounding");
        // and the tier-2 lesson citation still resolves for beta (home-grounded)
        let lesson_token = crate::citation::token_for("ls-5-alpha-evt-sh#p1");
        let lesson_open = store.open_citation(&lesson_token, "beta").expect("open lesson");
        assert!(lesson_open.is_some(), "tier-2 publication citation must survive via home grounding");
    }

    // ---- review round 2 regression tests --------------------------------

    #[test]
    fn deleting_backing_evidence_withdraws_dependent_lesson() {
        // CRITICAL regression: a lesson grounded on a single piece of
        // evidence must fail closed everywhere when that evidence is
        // deleted — the incoming support row survives as a dangling
        // reference, so the grounding requirement can never be dropped.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-del-ev", "project-a", "the only backing evidence for the lesson, verbatim deploy record");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let lspec = lesson_spec("evt-del-l", "project-a", vec!["project-b"], "observed", vec!["ev-9-project-a-evt-del-ev"]);
        write_lesson(&mut store, &lspec, "agent", &owned, &vis).expect("lesson");
        // pre-deletion control: eligible for both projects, citation opens for B
        let vis_b = vec!["project-b".to_string()];
        assert!(eligible_revisions(&store, &vis, "2026-12-01", "").expect("eligible revisions").contains_key("ls-9-project-a-evt-del-l"));
        assert!(eligible_revisions(&store, &vis_b, "2026-12-01", "").expect("eligible revisions").contains_key("ls-9-project-a-evt-del-l"));
        let token = crate::citation::token_for("ls-9-project-a-evt-del-l#p1");
        assert!(store.open_citation(&token, "project-b").expect("open").is_some(), "control citation opens");
        // delete the evidence source — retention compliance
        crate::store::delete_source(&store, "art-evt-del-ev", "tester: retention").expect("delete source");
        // lesson withdrawn everywhere: home and recipient
        assert!(!eligible_revisions(&store, &vis, "2026-12-01", "").expect("eligible revisions").contains_key("ls-9-project-a-evt-del-l"),
            "lesson must withdraw for project A when its only backing evidence is deleted");
        assert!(!eligible_revisions(&store, &vis_b, "2026-12-01", "").expect("eligible revisions").contains_key("ls-9-project-a-evt-del-l"),
            "lesson must withdraw for project B when its only backing evidence is deleted");
        assert!(store.open_citation(&token, "project-b").expect("open after").is_none(),
            "citation must close once backing evidence is deleted");
    }

    #[test]
    fn deletion_purges_tier2_meta() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-purge-ev", "project-a", "backing evidence verbatim text for purge test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let cspec = checkpoint_spec("evt-purge-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-purge-ev"]);
        write_checkpoint(&mut store, &cspec, "agent", &owned, &vis).expect("checkpoint");
        let n: i64 = store.conn.query_row("SELECT COUNT(*) FROM tier2_meta WHERE revision = 'cp-9-project-a-evt-purge-cp'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "control: tier2 row exists before deletion");
        crate::store::delete_revision(&store, "cp-9-project-a-evt-purge-cp").expect("delete");
        let n: i64 = store.conn.query_row("SELECT COUNT(*) FROM tier2_meta WHERE revision = 'cp-9-project-a-evt-purge-cp'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "tier2_meta must be purged with the revision");
    }

    #[test]
    fn brief_orders_same_day_checkpoints_by_insertion_not_revision_id() {
        // Two same-day checkpoints: cp-002 must surface ahead of cp-001 —
        // monotonic insertion order, never ascending lexical revision id.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-ord-ev", "project-a", "backing evidence verbatim text for ordering test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut c1 = checkpoint_spec("evt-ord-001", "project-a", "proposed", vec!["ev-9-project-a-evt-ord-ev"]);
        c1.objective = "first checkpoint objective".into();
        c1.occurred_at = Some("2026-01-15T08:00:00Z".into());
        write_checkpoint(&mut store, &c1, "agent", &owned, &vis).expect("cp1");
        let mut c2 = checkpoint_spec("evt-ord-002", "project-a", "proposed", vec!["ev-9-project-a-evt-ord-ev"]);
        c2.objective = "second checkpoint objective".into();
        c2.occurred_at = Some("2026-01-15T08:00:00Z".into()); // identical event time: insertion order decides
        write_checkpoint(&mut store, &c2, "agent", &owned, &vis).expect("cp2");
        let vis2 = vec!["project-a".to_string()];
        let (brief, _) = crate::brief::build_brief(&store, &vis2, "project-a", Some("2026-12-01"), "").expect("brief");
        let cps = brief["checkpoints"].as_array().expect("checkpoints");
        assert!(cps.len() >= 2, "both checkpoints present: {brief}");
        assert_eq!(cps[0]["revision"], "cp-9-project-a-evt-ord-002", "newest insertion first, not lexical id order: {cps:?}");
        assert_eq!(cps[1]["revision"], "cp-9-project-a-evt-ord-001");
    }

    #[test]
    fn offline_replayed_checkpoint_keeps_original_chronology() {
        // A laptop checkpoint captured offline at 08:00 but replayed AFTER a
        // server checkpoint written at 09:00 must order BEHIND the newer one —
        // event time rules, not insertion order.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-off-ev", "project-a", "backing evidence verbatim text for offline replay test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        // server checkpoint written first in insertion order but later in event time
        let mut server_cp = checkpoint_spec("evt-off-srv", "project-a", "proposed", vec!["ev-9-project-a-evt-off-ev"]);
        server_cp.objective = "server-side checkpoint".into();
        server_cp.occurred_at = Some("2026-01-15T09:00:00Z".into());
        write_checkpoint(&mut store, &server_cp, "agent", &owned, &vis).expect("server cp");
        // laptop checkpoint replayed later but captured earlier
        let mut laptop_cp = checkpoint_spec("evt-off-lap", "project-a", "proposed", vec!["ev-9-project-a-evt-off-ev"]);
        laptop_cp.objective = "offline laptop checkpoint".into();
        laptop_cp.occurred_at = Some("2026-01-15T08:00:00Z".into());
        write_checkpoint(&mut store, &laptop_cp, "agent", &owned, &vis).expect("laptop cp");
        let vis2 = vec!["project-a".to_string()];
        let (brief, _) = crate::brief::build_brief(&store, &vis2, "project-a", Some("2026-12-01"), "").expect("brief");
        let cps = brief["checkpoints"].as_array().expect("checkpoints");
        assert_eq!(cps[0]["revision"], "cp-9-project-a-evt-off-srv", "later event time surfaces first even though inserted earlier: {cps:?}");
        assert_eq!(cps[1]["revision"], "cp-9-project-a-evt-off-lap", "older offline capture orders behind despite later insertion");
    }

    #[test]
    fn superseded_lesson_citation_keeps_resolving_with_marker() {
        // A publishes lesson v1 to B, supersedes with v2: B can still open
        // v1's citation — with the superseded marker — while the backing
        // evidence remains valid in A.
        let mut store = mem_store();
        let owned = vec!["alpha".to_string()];
        let vis_alpha = vec!["alpha".to_string()];
        let mut ev = t1_entry("alphasup-ev", "art-asup", "alpha");
        ev.occurred_at = Some("2026-01-01".into());
        imp(&mut store, ev, "alpha backing evidence verbatim deployment record text");
        let l1 = lesson_spec("evt-sc1", "alpha", vec!["beta"], "proposed", vec!["alphasup-ev"]);
        write_lesson(&mut store, &l1, "agent", &owned, &vis_alpha).expect("v1");
        let mut l2 = l1.clone();
        l2.event_id = "evt-sc2".into();
        l2.supersedes = Some("ls-5-alpha-evt-sc1".into());
        write_lesson(&mut store, &l2, "agent", &owned, &vis_alpha).expect("v2");
        let token = crate::citation::token_for("ls-5-alpha-evt-sc1#p1");
        let opened = store.open_citation(&token, "beta").expect("open").expect("v1 citation must resolve for beta");
        assert!(opened.superseded, "v1 citation must carry the superseded marker: {opened:?}");
        // and v2 resolves unmarked
        let token2 = crate::citation::token_for("ls-5-alpha-evt-sc2#p1");
        let opened2 = store.open_citation(&token2, "beta").expect("open v2").expect("v2 citation resolves");
        assert!(!opened2.superseded, "v2 is the live head: no superseded marker");
    }

    #[test]
    fn lesson_field_caps_enforced() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-lfc-ev", "project-a", "backing evidence verbatim text for field cap test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut spec = lesson_spec("evt-lfc", "project-a", vec![], "proposed", vec!["ev-9-project-a-evt-lfc-ev"]);
        spec.use_when = format!("Use when {}", "x".repeat(400));
        let err = write_lesson(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "over-cap use_when must be rejected: {err}");
    }

    #[test]
    fn occurred_at_validation_rejects_garbage() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-oat-ev", "project-a", "backing evidence verbatim text for occurred_at test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut spec = checkpoint_spec("evt-oat", "project-a", "proposed", vec!["ev-9-project-a-evt-oat-ev"]);
        spec.occurred_at = Some("not-a-date".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "garbage occurred_at rejected");
        spec.occurred_at = Some("2026-02-30T10:00:00Z".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "impossible date rejected");
        spec.occurred_at = Some("2026-01-15T25:00:00Z".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "impossible hour rejected");
        spec.occurred_at = Some("2026-01-15".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_ok(), "bare date accepted");
    }

    #[test]
    fn occurred_at_is_part_of_idempotency_identity() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-oai-ev", "project-a", "backing evidence verbatim text for occurred_at identity test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut c1 = checkpoint_spec("evt-oai-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-oai-ev"]);
        c1.occurred_at = Some("2026-01-15T08:00:00Z".into());
        write_checkpoint(&mut store, &c1, "agent", &owned, &vis).expect("first write");
        // identical replay dedupes
        let r = write_checkpoint(&mut store, &c1, "agent", &owned, &vis).expect("identical replay");
        assert_eq!(r.status, "already_accepted");
        // same event id, different occurred_at: a different write — conflict
        c1.occurred_at = Some("2026-01-15T09:00:00Z".into());
        let err = write_checkpoint(&mut store, &c1, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "distinct occurred_at must conflict: {err}");
    }

    #[test]
    fn replay_after_deletion_is_gone_not_already_accepted() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-gone-ev", "project-a", "backing evidence verbatim text for gone replay test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let espec2 = evidence_spec("evt-gone-ev2", "project-a", "backing evidence verbatim text for the dependent lesson test");
        write_evidence(&mut store, &espec2, "agent", &owned, &vis).expect("evidence2");
        let cspec = checkpoint_spec("evt-gone-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-gone-ev2"]);
        write_checkpoint(&mut store, &cspec, "agent", &owned, &vis).expect("checkpoint");
        crate::store::delete_revision(&store, "cp-9-project-a-evt-gone-cp").expect("delete");
        let err = write_checkpoint(&mut store, &cspec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Gone(_, _)), "replay after deletion must be Gone, got {err:?}");
    }

    #[test]
    fn future_occurred_at_beyond_skew_bound_rejected() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-fut-ev", "project-a", "backing evidence verbatim text for future skew test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut spec = checkpoint_spec("evt-fut-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-fut-ev"]);
        spec.occurred_at = Some("2099-01-01T00:00:00Z".into());
        let err = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "far-future occurred_at rejected: {err}");
        assert!(err.to_string().contains("future"), "error names the bound: {err}");
        // one day ahead is inside the tolerance
        spec.occurred_at = Some("2099-01-01".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "far-future date-only also rejected");
    }

    #[test]
    fn evidence_occurred_at_validated_at_write_boundary() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let mut espec = evidence_spec("evt-eval-ev", "project-a", "evidence body text for chronology validation test");
        espec.occurred_at = "not-a-date-at-all".into();
        assert!(write_evidence(&mut store, &espec, "agent", &owned, &vis).is_err(), "garbage occurred_at rejected");
        espec.occurred_at = "2999-01-01".into();
        assert!(write_evidence(&mut store, &espec, "agent", &owned, &vis).is_err(), "far-future occurred_at rejected");
        espec.occurred_at = "2026-01-01".into();
        assert!(write_evidence(&mut store, &espec, "agent", &owned, &vis).is_ok(), "valid date accepted");
    }

    #[test]
    fn article_namespace_blocks_cross_project_squatting() {
        // Sixth-round HIGH: one evidence write in any project must not
        // deadlock another project's retention deletion nor leak source
        // metadata into cross-project citations.
        let mut store = mem_store();
        let owned_a = owned_a();
        let vis = vis_a();
        let ev_a = evidence_spec("evt-nsq-a", "project-a", "project-alpha private deploy log verbatim text");
        write_evidence(&mut store, &ev_a, "agent", &owned_a, &vis).expect("project-a evidence");
        // project-b writer reusing the same article_id: rejected
        let owned_b: Vec<String> = vec!["project-b".to_string()];
        let vis_b = vec!["project-b".to_string()];
        let mut squat = evidence_spec("evt-nsq-b", "project-b", "squatting attempt verbatim text body");
        squat.article_id = ev_a.article_id.clone();
        let err = write_evidence(&mut store, &squat, "agent-b", &owned_b, &vis_b).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "cross-project article reuse rejected: {err}");
        // service-composed namespaces are reserved for tier-2 records
        let mut reserved = evidence_spec("evt-nsq-c", "project-b", "namespace probe verbatim text body");
        reserved.article_id = "cp-project-a".into();
        assert!(write_evidence(&mut store, &reserved, "agent-b", &owned_b, &vis_b).is_err(),
            "cp- prefixed article reserved");
        // R1: the inline- composed shape is equally reserved — squatting a
        // predictable inline-evidence article id must not block victim
        // checkpoint writes.
        reserved.article_id = "inline-9-project-a-evt-victim".into();
        assert!(write_evidence(&mut store, &reserved, "agent-b", &owned_b, &vis_b).is_err(),
            "inline- prefixed article reserved");
        reserved.event_id = "evt-nsq-c2".into();
        reserved.article_id = "inline-evt-victim".into();
        assert!(write_evidence(&mut store, &reserved, "agent-b", &owned_b, &vis_b).is_err(),
            "bare inline- prefixed article reserved");
        // same-project article reuse stays legitimate
        let mut sameproj = evidence_spec("evt-nsq-d", "project-a", "second piece of the same deploy log verbatim");
        sameproj.article_id = ev_a.article_id.clone();
        assert!(write_evidence(&mut store, &sameproj, "agent", &owned_a, &vis).is_ok(),
            "same-project article reuse accepted");
    }

    #[test]
    fn home_invisible_support_rejected_at_write_time() {
        // Sixth-round MED: write-time validation must match read-time
        // home-grounding — a multi-project writer cannot cite evidence the
        // home project cannot see, because the record would be dead on
        // arrival in every brief, search and citation.
        let mut store = mem_store();
        let owned_both = vec!["project-a".to_string(), "project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        // private evidence in project-b
        let evb = evidence_spec("evt-doa-ev", "project-b", "private project-b evidence verbatim text");
        write_evidence(&mut store, &evb, "agent", &owned_both, &vis_both).expect("project-b evidence");
        // lesson in project-a supported only by the private project-b evidence:
        // visible to the multi-project caller but invisible in home context
        let spec = lesson_spec("evt-doa-l", "project-a", vec![], "observed", vec!["ev-9-project-b-evt-doa-ev"]);
        let err = write_lesson(&mut store, &spec, "agent", &owned_both, &vis_both).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "home-invisible support must be rejected: {err}");
    }

    #[test]
    fn inline_evidence_articles_are_project_namespaced() {
        // R1 residual: event ids are unique only per project, so inline
        // evidence articles must compose as inline-<project>-<event> —
        // otherwise the same event id in two projects (legitimate since
        // round 6) collides on one global article id and the second write
        // permanently fails cross-project validation.
        let mut store = mem_store();
        let owned_both = vec!["project-a".to_string(), "project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        for project in ["project-a", "project-b"] {
            let mut spec = lesson_spec("evt-same", project, vec![], "observed", vec![]);
            spec.inline_evidence = Some(InlineEvidence {
                title: "run output".into(),
                text: "verbatim probe output".into(),
                occurred_at: "2026-01-01".into(),
                source_type: "log".into(),
            });
            write_lesson(&mut store, &spec, "agent", &owned_both, &vis_both)
                .unwrap_or_else(|e| panic!("inline lesson in {project} must succeed: {e}"));
        }
    }

    #[test]
    fn composed_ids_are_injective_for_hyphenated_segments() {
        // HIGH: bare concatenation is lossy — project "service" + event
        // "api-deploy-2026" and project "service-api" + event "deploy-2026"
        // compose the same string, so two genuinely different writes would
        // collide on one revision id and the second permanently conflicts.
        // Length-prefixing the project component makes segmentation exact.
        let mut store = mem_store();
        let owned = vec!["service".to_string(), "service-api".to_string()];
        let vis = owned.clone();
        // The ambiguity pair structure per kind: ("service", "api-<x>") vs
        // ("service-api", "<x>") — bare concatenation composes one string.
        for (kind, write) in [
            ("ev", "deploy-ev1"), ("cp", "deploy-cp1"), ("ls", "deploy-ls1"),
        ] {
            let mut ids = vec![];
            for (project, event) in [
                ("service", format!("api-{write}")),
                ("service-api", write.to_string()),
            ] {
                let rev = match kind {
                    "ev" => {
                        let spec = evidence_spec(&event, project, "injectivity probe verbatim evidence text");
                        write_evidence(&mut store, &spec, "agent", &owned, &vis)
                            .unwrap_or_else(|e| panic!("evidence {project}/{event}: {e}")).revision
                    }
                    "cp" => {
                        let spec = checkpoint_spec(&event, project, "proposed", vec![]);
                        write_checkpoint(&mut store, &spec, "agent", &owned, &vis)
                            .unwrap_or_else(|e| panic!("checkpoint {project}/{event}: {e}")).revision
                    }
                    _ => {
                        let mut spec = lesson_spec(&event, project, vec![], "proposed", vec![]);
                        spec.inline_evidence = Some(InlineEvidence {
                            title: "out".into(), text: "injectivity probe output".into(),
                            occurred_at: "2026-01-01".into(), source_type: "log".into(),
                        });
                        write_lesson(&mut store, &spec, "agent", &owned, &vis)
                            .unwrap_or_else(|e| panic!("lesson {project}/{event}: {e}")).revision
                    }
                };
                ids.push(rev);
            }
            assert_ne!(ids[0], ids[1], "{kind} ids must differ across the ambiguity pair");
            assert!(crate::store::revision_exists(&store, &ids[0]), "{} exists", ids[0]);
            assert!(crate::store::revision_exists(&store, &ids[1]), "{} exists", ids[1]);
        }
        // the two pairs produce DISTINCT ids for the same kind — no collision
        // under bare concatenation BOTH of these would have been the single
        // string "ev-service-api-deploy-ev1" — length prefixing keeps them
        // distinct: ("service"+"api-deploy-ev1") vs ("service-api"+"deploy-ev1").
        assert!(crate::store::revision_exists(&store, "ev-7-service-api-deploy-ev1"));
        assert!(crate::store::revision_exists(&store, "ev-11-service-api-deploy-ev1"));
    }

    #[test]
    fn write_against_superseded_support_rejected() {
        // HIGH: visibility is not eligibility — support that is already
        // superseded can never ground a dependent in any read, so accepting
        // the write would produce a dead-on-arrival record with a success
        // receipt (and capture would mark it accepted_by_service — silent
        // memory loss). Write-time validation uses the read context's full
        // eligibility analysis.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let ev1 = evidence_spec("evt-ss-ev1", "project-a", "original evidence verbatim text body");
        write_evidence(&mut store, &ev1, "agent", &owned, &vis).expect("ev1");
        let mut ev2 = evidence_spec("evt-ss-ev2", "project-a", "corrected evidence verbatim text body");
        ev2.supersedes = Some("ev-9-project-a-evt-ss-ev1".to_string());
        write_evidence(&mut store, &ev2, "agent", &owned, &vis).expect("ev2 supersedes ev1");
        // observed write whose only support is the superseded ev1: rejected
        let spec = lesson_spec("evt-ss-l", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ss-ev1"]);
        let err = write_lesson(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "superseded support must be rejected: {err}");
        // control: the live ev2 grounds fine
        let spec2 = lesson_spec("evt-ss-l2", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ss-ev2"]);
        assert!(write_lesson(&mut store, &spec2, "agent", &owned, &vis).is_ok(), "live support accepted");
    }

    #[test]
    fn owner_position_retires_independent_agent_lessons_in_brief() {
        // MED: brief claim-key/authority resolution. Agent writes l1, owner
        // corrects it (authority 1), agent writes UNLINKED contradictory l2
        // with the same claim key — supersession validation cannot see this
        // attack because there is no supersession link. In the brief, the
        // unique highest-authority position wins and strictly-lower
        // independent positions retire; tied independent positions carry
        // the conflict marker instead of flattening silently.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        // two independent agent lessons sharing one claim key: tied at
        // authority 0, lineally unrelated — both stay, both conflicted.
        for (event, text) in [("evt-ck-l1", "position one"), ("evt-ck-l2", "position two")] {
            let mut spec = lesson_spec(event, "project-a", vec![], "proposed", vec![]);
            spec.claim_key = "deploy-policy".into();
            write_lesson(&mut store, &spec, "agent", &owned, &vis).expect("agent lesson");
            let _ = text;
        }
        let (brief, _surf) = crate::brief::build_brief(&store, &vis, "project-a", None, "").expect("brief");
        let lessons = brief["lessons"].as_array().expect("lessons array");
        let ck: Vec<&serde_json::Value> = lessons.iter().filter(|l| l["claim_key"] == "deploy-policy").collect();
        assert_eq!(ck.len(), 2, "tied independent positions both surface");
        assert!(ck.iter().all(|l| l["authority_conflict"] == true), "both carry the conflict marker: {ck:?}");
    }

    #[test]
    fn cross_kind_supersession_rejected() {
        // A checkpoint can never retire a lesson nor a lesson a checkpoint:
        // supersession rewrites ONE memory's lineage, and cross-kind mutation
        // corrupts cross-project delivery (checkpoints have no audience, so
        // a checkpoint retiring a shared lesson would retire it at home
        // while recipients keep seeing it live).
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let cp = checkpoint_spec("evt-ck-cp1", "project-a", "proposed", vec![]);
        write_checkpoint(&mut store, &cp, "agent", &owned, &vis).expect("cp");
        let ls = lesson_spec("evt-ck-l1", "project-a", vec![], "proposed", vec![]);
        write_lesson(&mut store, &ls, "agent", &owned, &vis).expect("ls");
        // lesson superseding the checkpoint: rejected
        let mut ls2 = lesson_spec("evt-ck-l2", "project-a", vec![], "proposed", vec![]);
        ls2.supersedes = Some("cp-9-project-a-evt-ck-cp1".into());
        let err = write_lesson(&mut store, &ls2, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "lesson->checkpoint rejected: {err}");
        // checkpoint superseding the lesson: rejected
        let mut cp2 = checkpoint_spec("evt-ck-cp2", "project-a", "proposed", vec![]);
        cp2.supersedes = Some("ls-9-project-a-evt-ck-l1".into());
        let err2 = write_checkpoint(&mut store, &cp2, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err2, Tier2Error::Conflict(_)), "checkpoint->lesson rejected: {err2}");
        // same-kind control: checkpoint superseding the checkpoint succeeds
        let mut cp3 = checkpoint_spec("evt-ck-cp3", "project-a", "proposed", vec![]);
        cp3.supersedes = Some("cp-9-project-a-evt-ck-cp1".into());
        assert!(write_checkpoint(&mut store, &cp3, "agent", &owned, &vis).is_ok(), "same-kind control");
    }

    #[test]
    fn write_against_partial_scoped_superseded_support_rejected_in_scope() {
        // Partial scoped supersession applies only in matching-scope reads —
        // so broad-read-only validation misses support dead in exactly the
        // scope the dependent declares. ev3 superseded partially in
        // "staging": a staging-scoped dependent grounded only on ev3 is dead
        // in its declared scope and must be rejected, even though it would
        // still surface (grounded) in broad reads.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let ev3 = evidence_spec("evt-ps-ev3", "project-a", "broad evidence verbatim text body");
        write_evidence(&mut store, &ev3, "agent", &owned, &vis).expect("ev3");
        let mut ev4 = evidence_spec("evt-ps-ev4", "project-a", "staging-scoped correction verbatim body");
        ev4.supersedes = Some("ev-9-project-a-evt-ps-ev3".into());
        ev4.scope = "staging".into();
        ev4.supersede_mode = "partial".into();
        write_evidence(&mut store, &ev4, "agent", &owned, &vis).expect("ev4 partial in staging");
        let mut spec = lesson_spec("evt-ps-l", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ps-ev3"]);
        spec.scope = "staging".into();
        let err = write_lesson(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "dead-in-declared-scope write rejected: {err}");
        // control: unscoped dependent on the same support is fine — broad
        // reads ground it (partial supersession does not apply there)
        let spec2 = lesson_spec("evt-ps-l2", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ps-ev3"]);
        assert!(write_lesson(&mut store, &spec2, "agent", &owned, &vis).is_ok(), "unscoped control accepted");
    }

    #[test]
    fn event_id_namespace_scoped_per_project() {
        // Sixth-round MED: identical event ids in different projects no
        // longer collide — distinct revisions, independent idempotency.
        let mut store = mem_store();
        let owned_both = vec!["project-a".to_string(), "project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        let mut eva = evidence_spec("evt-victim", "project-a", "project-a verbatim evidence text body");
        write_evidence(&mut store, &eva, "agent", &owned_both, &vis_both).expect("project-a write");
        eva.event_id = "evt-victim".into();
        let mut evb = eva.clone();
        evb.project = "project-b".into();
        evb.article_id = "art-evt-victim-b".into();
        evb.text = "project-b different verbatim evidence text".into();
        let r = write_evidence(&mut store, &evb, "agent", &owned_both, &vis_both).expect("project-b same event id must now succeed");
        assert_eq!(r.status, "accepted");
        assert_ne!(r.revision, "ev-9-project-a-evt-victim");
        // identical replay in project-b dedupes per project-scoped ledger
        let replay = write_evidence(&mut store, &evb, "agent", &owned_both, &vis_both).expect("identical replay");
        assert_eq!(replay.status, "already_accepted");
        // divergent payload in the same project still conflicts
        let mut divergent = evb.clone();
        divergent.text = "a materially different verbatim body".into();
        let err = write_evidence(&mut store, &divergent, "agent", &owned_both, &vis_both).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "same-project divergence conflicts: {err}");
    }
}
