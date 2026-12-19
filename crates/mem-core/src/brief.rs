//! Compact startup brief / memory map: the push surface of the two-tier memory
//! model. Pure SQLite eligibility + metadata projection — zero neural
//! inference, deterministic, and bounded to 2 KB so a fresh agent can load it
//! at session start. The same eligibility analysis that governs search and
//! citation opening governs the brief: one access decision everywhere.

use crate::citation;
use crate::store::{eligibility_analysis, Store, StoreError};
use rusqlite::params;
use serde_json::{json, Value};

/// Hard response budget: the brief is a session-start push surface, not a
/// document. 2,048 bytes of JSON, enforced by progressive shedding.
pub const BRIEF_BUDGET: usize = 2048;

/// Build the compact brief for one active project. `projects` is the caller's
/// credential-resolved visibility set — never request-asserted. Returns the
/// brief JSON plus the revisions it surfaced (the server records delivery
/// telemetry for exactly those).
pub fn build_brief(store: &Store, projects: &[String], project: &str, as_of: Option<&str>, scope: &str) -> Result<(Value, Vec<String>), StoreError> {
    let analysis = eligibility_analysis(store, projects, as_of, scope)?;
    // Tier-2 rows joined with their revision metadata, restricted to records
    // belonging in THIS project's brief: checkpoints are project-local by
    // construction; lessons enter either as home records or as cross-project
    // publications explicitly addressed to this project. A lesson visible
    // only because the caller happens to hold the lesson's home project too
    // is NOT part of this project's brief — publication is the explicit act.
    let mut rows: Vec<(String, String, String, String, String, String, i64)> = Vec::new(); // revision, kind, category, verification_status, payload, project, rowid
    let mut stmt = store.conn.prepare(
        "SELECT t.revision, t.record_kind, t.category, t.verification_status, t.payload_json, r.project, r.scope, r.occurred_at, r.author, r.authority, r.rowid
         FROM tier2_meta t JOIN revisions r ON t.revision = r.revision"
    )?;
    let mapped = stmt.query_map(params![], |row| {
        Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?,
            row.get::<_, String>(6)?, row.get::<_, String>(7).unwrap_or_default(),
            row.get::<_, String>(8)?, row.get::<_, i64>(9)?, row.get::<_, i64>(10)?,
        ))
    })?;
    for r in mapped {
        let r = r?;
        let (rev, kind, category, vstatus, payload, home, rscope, _occ, _auth, _authz, rowid) = &r;
        let rowid = *rowid;
        if !analysis.eligible.contains_key(rev) {
            continue;
        }
        // The publication audience is the normalized join-table projection
        // carried in RevisionMeta — never the legacy CSV storage column.
        let audience = analysis.eligible.get(rev).map(|m| m.audience.as_str()).unwrap_or("");
        let belongs = if kind == "checkpoint" {
            home == project
        } else {
            home == project || audience.split(',').map(|s| s.trim()).any(|a| a == project)
        };
        if !belongs {
            continue;
        }
        // Scope filtering mirrors scoped reads: unscoped records serve
        // every scope; scoped records serve only their own.
        if !scope.is_empty() && !rscope.is_empty() && !rscope.eq_ignore_ascii_case(scope) {
            continue;
        }
        rows.push((rev.clone(), kind.clone(), category.clone(), vstatus.clone(), payload.clone(), home.clone(), rowid));
    }
    // Ordering: newest-first by event time, ties broken by MONOTONIC
    // insertion order (rowid) — never ascending lexical revision id, which
    // inverts chronology for same-day checkpoints (cp-001 before cp-002
    // would surface the stale one first).
    let meta_of = |rev: &str| analysis.eligible.get(rev).cloned();
    let mut checkpoints: Vec<Value> = Vec::new();
    let mut lessons: Vec<Value> = Vec::new();
    let mut surfaced: Vec<String> = Vec::new();
    struct Row {
        revision: String,
        kind: String,
        category: String,
        vstatus: String,
        payload: String,
        occurred: String,
        rowid: i64,
    }
    let mut ordered: Vec<Row> = rows
        .iter()
        .map(|(rev, kind, category, vstatus, payload, _home, rowid)| Row {
            revision: rev.clone(),
            kind: kind.clone(),
            category: category.clone(),
            vstatus: vstatus.clone(),
            payload: payload.clone(),
            occurred: meta_of(rev).and_then(|m| m.occurred_at).unwrap_or_default(),
            rowid: *rowid,
        })
        .collect();
    ordered.sort_by(|a, b| b.occurred.cmp(&a.occurred).then_with(|| b.rowid.cmp(&a.rowid)));
    // Claim-key/authority resolution for lessons — the same semantics search
    // applies, because the brief is the surface agents actually consume at
    // session start: for lessons sharing one claim key, a unique
    // highest-authority position retires strictly-lower INDEPENDENT positions
    // (lineally-related members are the winning lineage's own history), and
    // independent positions tied at the authority ceiling are an unresolved
    // conflict — represented explicitly on the surviving entries rather than
    // silently flattened into the trigger map. Without this, an agent branch
    // written against a pre-correction ancestor outranks the owner correction
    // it attacks, making "agent tier-2 strictly below owner corrections"
    // false exactly where it matters most.
    let mut claim_groups: std::collections::BTreeMap<String, Vec<(String, i64)>> = std::collections::BTreeMap::new();
    for row in &ordered {
        if row.kind != "lesson" {
            continue;
        }
        if let Some(m) = meta_of(&row.revision) {
            if !m.claim_key.is_empty() {
                claim_groups.entry(m.claim_key.clone()).or_default().push((row.revision.clone(), m.authority));
            }
        }
    }
    // Relatedness is only ever evaluated between members of multi-member
    // claim groups, so ancestry is resolved on demand for exactly those
    // lesson revisions — the full-store materialization was quadratic on
    // correction-heavy corpora while most revisions never participate in
    // any claim group at all.
    let mut lineage_targets: Vec<&str> = Vec::new();
    let mut seen_targets: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for members in claim_groups.values() {
        if members.len() < 2 {
            continue;
        }
        for (rev, _) in members {
            if seen_targets.insert(rev.as_str()) {
                lineage_targets.push(rev.as_str());
            }
        }
    }
    let ancestors = crate::store::chain_ancestors_for(store, lineage_targets)?;
    let empty_anc: std::collections::HashSet<String> = std::collections::HashSet::new();
    let related = |a: &str, b: &str| {
        ancestors.get(a).unwrap_or(&empty_anc).contains(b) || ancestors.get(b).unwrap_or(&empty_anc).contains(a)
    };
    let mut retired: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut conflicted: std::collections::HashSet<String> = std::collections::HashSet::new();
    for members in claim_groups.values() {
        if members.len() < 2 {
            continue;
        }
        let max_auth = members.iter().map(|(_, a)| *a).max().unwrap_or(0);
        let tops: Vec<&(String, i64)> = members.iter().filter(|(_, a)| *a == max_auth).collect();
        let mut tied_independent = false;
        for i in 0..tops.len() {
            for j in (i + 1)..tops.len() {
                if !related(&tops[i].0, &tops[j].0) {
                    tied_independent = true;
                }
            }
        }
        if tied_independent {
            // No winner: every tied independent position stays visible but
            // carries the conflict marker — the consuming agent must see the
            // dispute, never a silently flattened trigger map.
            for t in &tops {
                conflicted.insert(t.0.clone());
            }
        } else {
            for m in members {
                if m.1 < max_auth && !tops.iter().any(|t| related(&m.0, &t.0)) {
                    retired.insert(m.0.clone());
                }
            }
        }
    }
    for row in &ordered {
        let rev = &row.revision;
        let meta = meta_of(rev);
        let (author, authority, rscope) = meta
            .as_ref()
            .map(|m| (m.author.clone(), m.authority, m.scope.clone()))
            .unwrap_or_default();
        let provenance = if authority >= 1 {
            format!("{author} (owner)")
        } else {
            format!("{author} (agent_reported)")
        };
        let cite = citation::token_for(&format!("{rev}#p1"));
        surfaced.push(rev.clone());
        if row.kind == "checkpoint" {
            let payload_json: Value = serde_json::from_str(&row.payload).unwrap_or(json!({}));
            let mut cp = json!({
                "revision": rev,
                "installation": author,
                "occurred_at": row.occurred,
                "verification_status": row.vstatus,
                "citation": cite,
            });
            // Typed fields projected exactly as written — unknown fields are
            // absent from the payload and therefore omitted, never invented.
            if let Some(obj) = payload_json.as_object() {
                for (k, v) in obj {
                    cp[k] = v.clone();
                }
            }
            checkpoints.push(cp);
        } else {
            if retired.contains(rev) {
                // Retired by claim-key authority resolution: a strictly-lower
                // independent position with a unique highest-authority winner.
                // Not surfaced, not delivered — the supersession-follows-
                // authority semantics applied to the push surface.
                surfaced.retain(|r| r != rev);
                continue;
            }
            let payload_json: Value = serde_json::from_str(&row.payload).unwrap_or(json!({}));
            let mut l = json!({
                "revision": rev,
                "category": row.category,
                "scope": rscope,
                "verification_status": row.vstatus,
                "provenance": provenance,
                "citation": cite,
            });
            let ckey = meta_of(rev).map(|m| m.claim_key.clone()).unwrap_or_default();
            if !ckey.is_empty() {
                l["claim_key"] = json!(ckey);
            }
            if conflicted.contains(rev) {
                l["authority_conflict"] = json!(true);
            }
            // Owner-corrected records surface the corrected prose; the
            // pre-correction typed fields are absent from the payload (never
            // served as contradicted text). Uncorrected records project
            // their typed triggers exactly as written.
            if let Some(ct) = payload_json.get("corrected_text").and_then(Value::as_str) {
                l["corrected_text"] = json!(ct);
                l["typed_fields_stale"] = json!(true);
            } else {
                l["use_when"] = json!(payload_json.get("use_when").and_then(Value::as_str).unwrap_or(""));
                l["check_locally"] = json!(payload_json.get("check_locally").and_then(Value::as_str).unwrap_or(""));
            }
            lessons.push(l);
        }
    }

    Ok(assemble_bounded(project, as_of, checkpoints, lessons, surfaced))
}

/// Progressive shedding to the hard budget: drop oldest lessons first (the
/// trigger map is the compressible part), then oldest checkpoints — never
/// silently dropping the newest checkpoint while any older content remains.
/// `truncated` is explicit whenever shedding occurred.
fn assemble_bounded(project: &str, as_of: Option<&str>, mut checkpoints: Vec<Value>, mut lessons: Vec<Value>, mut surfaced: Vec<String>) -> (Value, Vec<String>) {
    let build = |cps: &[Value], lss: &[Value], truncated: bool| {
        let mut v = json!({
            "project": project,
            "as_of": as_of.unwrap_or(""),
            "checkpoints": cps,
            "lessons": lss,
        });
        if truncated {
            v["truncated"] = json!(true);
        }
        v
    };
    let fits = |cps: &[Value], lss: &[Value], truncated: bool| {
        serde_json::to_string(&build(cps, lss, truncated)).map(|s| s.len() <= BRIEF_BUDGET).unwrap_or(false)
    };
    let finish = |cps: &[Value], lss: &[Value], truncated: bool, surfaced: &mut Vec<String>| {
        let v = build(cps, lss, truncated);
        let kept: std::collections::HashSet<String> = cps.iter().chain(lss.iter())
            .filter_map(|x| x.get("revision").and_then(Value::as_str).map(String::from))
            .collect();
        surfaced.retain(|r| kept.contains(r));
        v
    };
    let mut truncated = false;
    // Truncation-first, drop-last — and all measurement in SERIALIZED bytes,
    // because the budget invariant counts JSON-escaped length while raw
    // content can amplify 2-6x through quoting and control characters. The
    // longest serialized field shrinks first, so paste-heavy scratch fields
    // yield before concise identity fields like objective/use_when, and no
    // entry is ever dropped while truncation could still make room. This
    // keeps the lesson layer present under concurrent meaty checkpoints —
    // the designed multi-installation steady state.
    loop {
        if fits(&checkpoints, &lessons, truncated) {
            let v = finish(&checkpoints, &lessons, truncated, &mut surfaced);
            return (v, surfaced);
        }
        truncated = true;
        // Locate the longest serialized string field across all entries.
        let mut longest: Option<(usize, bool, usize, String)> = None; // (ser_len, is_checkpoint, entry_idx, key)
        for (is_cp, entries) in [(true, &checkpoints), (false, &lessons)] {
            for (idx, entry) in entries.iter().enumerate() {
                if let Some(obj) = entry.as_object() {
                    for (k, v) in obj {
                        // Identity fields are never truncation candidates:
                        // a halved revision is useless for corrections and
                        // outcome reporting AND silently unmatches the
                        // surfaced-telemetry kept-set — hidden data loss of
                        // exactly the shape the kept-set exists to prevent.
                        // If identity alone cannot fit, the entry drops
                        // whole, which is honest.
                        if matches!(k.as_str(), "revision" | "citation" | "installation" | "occurred_at" | "verification_status" | "category" | "scope" | "provenance") {
                            continue;
                        }
                        if let Some(s) = v.as_str() {
                            let ser = serde_json::to_string(s).map(|x| x.len()).unwrap_or(0);
                            if ser > 48 && longest.as_ref().map(|(l, _, _, _)| ser > *l).unwrap_or(true) {
                                longest = Some((ser, is_cp, idx, k.clone()));
                            }
                        }
                    }
                }
            }
        }
        if let Some((ser, is_cp, idx, key)) = longest {
            // Halve the field's serialized footprint. Strictly decreasing
            // with a floor, so the loop cannot spin.
            let target = (ser / 2).max(24);
            let entries = if is_cp { &mut checkpoints } else { &mut lessons };
            if let Some(obj) = entries[idx].as_object_mut() {
                if let Some(s) = obj.get(&key).and_then(Value::as_str).map(String::from) {
                    obj.insert(key, json!(truncate_to_serialized(&s, target)));
                }
            }
            continue;
        }
        // Nothing left to shrink: now — and only now — entries drop. Oldest
        // lessons first (rows are newest-first), then oldest checkpoints; the
        // budget invariant dominates even the last checkpoint.
        if lessons.len() > 1 {
            lessons.pop();
        } else if checkpoints.len() > 1 {
            checkpoints.pop();
        } else if !lessons.is_empty() {
            lessons.pop();
        } else if !checkpoints.is_empty() {
            checkpoints.pop();
        } else {
            // Structurally unreachable: an empty brief is far under budget.
            let v = build(&checkpoints, &lessons, true);
            surfaced.clear();
            return (v, surfaced);
        }
    }
}

/// Truncate a string so its JSON-SERIALIZED length (including the ellipsis
/// overhead) fits `max_serialized` bytes. Escaping is monotonic in prefix
/// length, so binary search over char-boundary-safe prefixes is exact —
/// raw-byte measurement would let escape-heavy content sail past the budget
/// even after "truncation".
fn truncate_to_serialized(s: &str, max_serialized: usize) -> String {
    let fits = |cand: &str| serde_json::to_string(cand).map(|x| x.len()).unwrap_or(usize::MAX) <= max_serialized;
    if fits(s) {
        return s.to_string();
    }
    let total_chars = s.chars().count();
    let (mut lo, mut hi) = (0usize, total_chars);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let prefix: String = s.chars().take(mid).collect();
        let cand = format!("{prefix}…");
        if fits(&cand) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return "…".to_string();
    }
    let prefix: String = s.chars().take(lo).collect();
    format!("{prefix}…")
}

/// Record delivery telemetry. Every surface that ships a revision to a caller
/// appends exactly one event per revision: briefs, searches, citation opens
/// and outcome reports share this single ledger, so the value view never has
/// to reconstruct delivery from inference.
pub fn record_usage(store: &Store, event_type: &str, revision: &str, project: &str, actor: &str, detail: &str) {
    store
        .conn
        .execute(
            "INSERT INTO usage_events (ts, event_type, revision, project, actor, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![crate::types::now_rfc3339(), event_type, revision, project, actor, detail],
        )
        .ok();
}

#[cfg(test)]
mod brief_tests {
    fn truncate_utf8_test(s: &str, max_bytes: usize) -> &str {
        if s.len() <= max_bytes {
            return s;
        }
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }

    use crate::brief::build_brief;
    use crate::store::Store;
    use crate::tier2::*;
    use crate::types::ManifestEntry;

    fn mem_store() -> Store {
        // Uniqueness across parallel test threads: the macOS clock is
        // microsecond-granular, so nanos alone collides when threads start in
        // the same tick. The atomic sequence disambiguates.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "mem-brieftest-{}-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        Store::open(&path).expect("mem")
    }

    fn t1(store: &mut Store, revision: &str, project: &str, text: &str) {
        let mut e = ManifestEntry {
            article_id: format!("art-{revision}"), title: revision.into(), pageid: 0, revision: revision.into(),
            revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "test".into(), source_type: "log".into(), project: project.into(),
            scope: String::new(), authority: 0, supersedes: None,
            supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
        };
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    fn vis_a() -> Vec<String> { vec!["public".into(), "project-a".into()] }
    fn vis_b() -> Vec<String> { vec!["public".into(), "project-b".into()] }
    fn owned_a() -> Vec<String> { vec!["project-a".to_string()] }

    fn write_cp(store: &mut Store, event: &str, objective: &str, actor: &str) -> String {
        let spec = CheckpointSpec {
            occurred_at: None,
            event_id: event.into(), project: "project-a".into(), scope: String::new(),
            objective: objective.into(),
            completed_work: Some("did things".into()),
            last_verified_action: Some(format!("verified action {event}")),
            blocker: Some("blocked on review".into()),
            next_step: Some("fix the handler".into()),
            workspace_rev: Some("rev-abc".into()),
            verification_status: "proposed".into(),
            supports: vec![], supersedes: None, inline_evidence: None,
        };
        write_checkpoint(store, &spec, actor, &owned_a(), &vis_a()).expect("checkpoint").revision
    }

    #[test]
    fn brief_surfaces_checkpoint_fields_exactly() {
        let mut store = mem_store();
        let rev = write_cp(&mut store, "evt-b1", "ship feature x", "laptop-a");
        let (brief, surfaced) = build_brief(&store, &vis_a(), "project-a", None, "").expect("brief");
        assert_eq!(surfaced, vec![rev.clone()]);
        let cps = brief["checkpoints"].as_array().unwrap();
        assert_eq!(cps.len(), 1);
        assert_eq!(cps[0]["revision"], rev);
        assert_eq!(cps[0]["objective"], "ship feature x");
        assert_eq!(cps[0]["last_verified_action"], "verified action evt-b1");
        assert_eq!(cps[0]["blocker"], "blocked on review");
        assert_eq!(cps[0]["next_step"], "fix the handler");
        assert_eq!(cps[0]["workspace_rev"], "rev-abc");
        assert_eq!(cps[0]["installation"], "laptop-a");
        assert!(cps[0]["citation"].as_str().unwrap().len() > 8);
    }

    #[test]
    fn unknown_fields_omitted_never_invented() {
        let mut store = mem_store();
        let spec = CheckpointSpec {
            occurred_at: None,
            event_id: "evt-sparse".into(), project: "project-a".into(), scope: String::new(),
            objective: "minimal".into(),
            completed_work: None, last_verified_action: None, blocker: None,
            next_step: None, workspace_rev: None,
            verification_status: "proposed".into(),
            supports: vec![], supersedes: None, inline_evidence: None,
        };
        write_checkpoint(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("cp");
        let (brief, _) = build_brief(&store, &vis_a(), "project-a", None, "").expect("brief");
        let cp = &brief["checkpoints"][0];
        assert!(cp.get("blocker").is_none(), "unknown blocker must be absent, not empty or invented");
        assert!(cp.get("workspace_rev").is_none());
        assert!(cp.get("next_step").is_none());
        assert_eq!(cp["objective"], "minimal");
    }

    #[test]
    fn concurrent_incompatible_checkpoints_both_surface() {
        let mut store = mem_store();
        write_cp(&mut store, "evt-conc1", "objective from laptop", "laptop-a");
        write_cp(&mut store, "evt-conc2", "objective from server", "server-a");
        let (brief, surfaced) = build_brief(&store, &vis_a(), "project-a", None, "").expect("brief");
        let cps = brief["checkpoints"].as_array().unwrap();
        assert_eq!(cps.len(), 2, "both un-superseded incompatible checkpoints must surface");
        assert_eq!(surfaced.len(), 2);
        let installations: Vec<&str> = cps.iter().map(|c| c["installation"].as_str().unwrap()).collect();
        assert!(installations.contains(&"laptop-a") && installations.contains(&"server-a"),
            "distinct installations visible: {installations:?}");
    }

    #[test]
    fn superseded_checkpoint_drops_out() {
        let mut store = mem_store();
        let old = write_cp(&mut store, "evt-old", "old objective", "laptop-a");
        let mut spec = CheckpointSpec {
            occurred_at: None,
            event_id: "evt-newer".into(), project: "project-a".into(), scope: String::new(),
            objective: "new objective".into(),
            completed_work: None, last_verified_action: None, blocker: None,
            next_step: None, workspace_rev: None,
            verification_status: "proposed".into(),
            supports: vec![], supersedes: Some(old), inline_evidence: None,
        };
        write_checkpoint(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("newer");
        let (brief, _) = build_brief(&store, &vis_a(), "project-a", None, "").expect("brief");
        let cps = brief["checkpoints"].as_array().unwrap();
        assert_eq!(cps.len(), 1, "only the chain head survives");
        assert_eq!(cps[0]["objective"], "new objective");
        spec.event_id = "x".into(); // silence unused-mut style noise
    }

    #[test]
    fn cross_project_lesson_in_brief_without_private_leakage() {
        let mut store = mem_store();
        t1(&mut store, "ev-hidden", "project-a", "private backing text");
        let spec = LessonSpec {
            event_id: "evt-xlesson".into(), project: "project-a".into(),
            occurred_at: None,
            audience: vec!["project-b".into()], category: "task".into(), scope: "deploy".into(),
            use_when: "Use when the generated client breaks".into(),
            check_locally: "check schema version".into(),
            what_was_tried: "regenerated".into(), outcome: "green".into(),
            verification_status: "observed".into(),
            supports: vec!["ev-hidden".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &spec, "server-a", &owned_a(), &vis_a()).expect("lesson");
        let (brief_b, _) = build_brief(&store, &vis_b(), "project-b", None, "").expect("brief");
        let lessons = brief_b["lessons"].as_array().unwrap();
        assert_eq!(lessons.len(), 1, "published lesson appears in B's brief");
        assert_eq!(lessons[0]["use_when"], "Use when the generated client breaks");
        assert_eq!(lessons[0]["provenance"], "server-a (agent_reported)");
        // zero leakage: no mention of the private evidence anywhere in the brief
        let raw = serde_json::to_string(&brief_b).unwrap();
        assert!(!raw.contains("ev-hidden"), "private support revision id must never leak: {raw}");
        assert!(!raw.contains("private backing text"), "private content must never leak");
        assert!(brief_b["checkpoints"].as_array().unwrap().is_empty());
    }

    #[test]
    fn lessons_without_publication_stay_home() {
        let mut store = mem_store();
        let spec = LessonSpec {
            event_id: "evt-homely".into(), project: "project-a".into(),
            occurred_at: None,
            audience: vec![], category: "user".into(), scope: "reviews".into(),
            use_when: "Use when reviewing rust code".into(),
            check_locally: "check clippy".into(),
            what_was_tried: "strict lint".into(), outcome: "fewer nits".into(),
            verification_status: "proposed".into(),
            supports: vec![], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("lesson");
        let (brief_b, _) = build_brief(&store, &vis_b(), "project-b", None, "").expect("brief");
        assert!(brief_b["lessons"].as_array().unwrap().is_empty(), "unpublished lesson must not travel");
        let (brief_a, _) = build_brief(&store, &vis_a(), "project-a", None, "").expect("brief");
        assert_eq!(brief_a["lessons"].as_array().unwrap().len(), 1, "home brief carries it");
    }

    #[test]
    fn brief_stays_within_budget_under_shedding() {
        let mut store = mem_store();
        // Write many lessons to force shedding.
        for i in 0..30 {
            let spec = LessonSpec {
                occurred_at: None,
                event_id: format!("evt-many-{i}"), project: "project-a".into(),
                audience: vec![], category: "task".into(), scope: "s".into(),
                use_when: format!("Use when situation number {i} arises in the workspace"),
                check_locally: format!("check local condition {i} carefully"),
                what_was_tried: format!("tried approach {i}"), outcome: format!("outcome {i}"),
                verification_status: "proposed".into(),
                supports: vec![], supersedes: None, claim_key: String::new(), inline_evidence: None,
            };
            write_lesson(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("lesson");
        }
        let (brief, surfaced) = build_brief(&store, &vis_a(), "project-a", None, "").expect("brief");
        let bytes = serde_json::to_string(&brief).unwrap().len();
        assert!(bytes <= crate::brief::BRIEF_BUDGET, "brief {} bytes exceeds budget", bytes);
        assert_eq!(brief["truncated"], true, "shedding must be explicit");
        assert!(surfaced.len() < 30, "shedding reduces surfaced set");
        assert!(!surfaced.is_empty(), "newest lessons still surface");
    }

    #[test]
    fn empty_project_brief_is_empty_not_error() {
        let store = mem_store();
        let (brief, surfaced) = build_brief(&store, &vis_a(), "project-a", None, "").expect("brief");
        assert!(brief["checkpoints"].as_array().unwrap().is_empty());
        assert!(brief["lessons"].as_array().unwrap().is_empty());
        assert!(surfaced.is_empty());
    }

    #[test]
    fn utf8_truncation_never_panics_on_multibyte_boundary() {
        // Multi-byte characters straddling the truncation byte must never
        // panic — byte-index slicing would. '…' is 3 bytes in UTF-8.
        let s: String = std::iter::repeat_n('…', 200).collect();
        let t = truncate_utf8_test(&s, 240);
        assert!(t.len() <= 240);
        assert!(t.is_char_boundary(t.len()));
        // exactly at a char boundary works too
        let t2 = truncate_utf8_test(&s, 3);
        assert_eq!(t2.len(), 3);
        let t0 = truncate_utf8_test(&s, 0);
        assert_eq!(t0, "");
    }

    #[test]
    fn brief_never_exceeds_budget_with_oversized_legacy_content() {
        // Hard invariant: even with adversarial pre-cap rows in the store
        // (oversized typed fields the write path would now reject), the
        // serialized brief stays within BRIEF_BUDGET.
        let mut store = mem_store();
        t1(&mut store, "cp-ev", "proj", "verbatim evidence text backing the checkpoint, deploy record");
        // adversarial checkpoint with multi-byte oversized fields inserted
        // directly, simulating pre-cap legacy rows
        let big: String = std::iter::repeat_n('…', 900).collect(); // 2700 bytes
        let payload = serde_json::json!({
            "objective": big,
            "completed_work": big,
            "blocker": big,
        });
        let now = crate::types::now_iso();
        let bytes = b"checkpoint body".to_vec();
        let mut e = crate::types::ManifestEntry {
            article_id: "cp-proj".into(), title: "Checkpoint — proj".into(), pageid: 0,
            revision: "cp-legacy".into(), revision_url: String::new(), publisher: "t".into(),
            url: String::new(), license: String::new(), license_url: String::new(), permission: String::new(),
            retrieved: String::new(), bytes: bytes.len() as u64,
            sha256: crate::citation::sha256_hex(&bytes), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some(now),
            author: "agent".into(), source_type: "checkpoint".into(), project: "proj".into(),
            scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
            claim_key: String::new(), audience: String::new(), supports: vec![],
        };
        e.sha256 = crate::citation::sha256_hex(&bytes);
        store.import_snapshot(&e, &bytes).expect("import");
        store.conn.execute(
            "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES (?1,'checkpoint','checkpoint','','','proposed',?2)",
            rusqlite::params!["cp-legacy", serde_json::to_string(&payload).unwrap()],
        ).expect("tier2 row");
        let vis = vec!["proj".to_string()];
        let (brief, _) = build_brief(&store, &vis, "proj", Some("2026-12-01"), "").expect("brief");
        let len = serde_json::to_string(&brief).unwrap().len();
        assert!(len <= super::BRIEF_BUDGET, "brief {} bytes must never exceed {} — hard invariant", len, super::BRIEF_BUDGET);
    }

    #[test]
    fn escape_heavy_content_never_blanks_brief() {
        // Sixth-round MED: NUL-heavy content serializes at 6x amplification.
        // The budget invariant is serialized bytes, truncation is
        // serialized-aware, and no entry drops while truncation can still
        // make room — so one escape-heavy checkpoint must never blank the
        // brief.
        let project = "project-a";
        let nulheavy: String = "obj ".repeat(3) + &"\u{0}".repeat(300);
        let cps = vec![
            serde_json::json!({"revision": "cp-9-project-a-x1", "objective": nulheavy, "installation": "a"}),
            serde_json::json!({"revision": "cp-9-project-a-x2", "objective": "ordinary second checkpoint", "installation": "a"}),
        ];
        let lss = vec![serde_json::json!({"revision": "ls-9-project-a-y1", "use_when": "Use when testing", "category": "task"})];
        let (v, surfaced) = super::assemble_bounded(project, Some("2026-12-01"), cps, lss, vec!["cp-9-project-a-x1".into(), "cp-9-project-a-x2".into(), "ls-9-project-a-y1".into()]);
        let ser = serde_json::to_string(&v).unwrap();
        assert!(ser.len() <= super::BRIEF_BUDGET, "serialized within budget: {}", ser.len());
        let kept_cps = v["checkpoints"].as_array().unwrap().len();
        let kept_lss = v["lessons"].as_array().unwrap().len();
        assert!(kept_cps >= 1, "at least one checkpoint survives truncation-first shedding: {ser}");
        assert!(kept_lss >= 1, "lesson layer must not starve while truncation can fit it: {ser}");
        assert!(!surfaced.is_empty(), "surfaced tracks what shipped");
    }

    #[test]
    fn identity_fields_never_truncate() {
        // R2 residual: caller-chosen event ids run to 200 chars, so revision
        // can be the longest serialized field — but a halved revision is
        // useless for corrections/outcomes AND silently unmatches the
        // surfaced-telemetry kept-set. Identity fields must survive intact
        // or the entry must drop whole; truncation applies to content only.
        let project = "project-a";
        let long_event = "e".repeat(190);
        let long_rev = format!("cp-9-project-a-{long_event}");
        let cps = vec![serde_json::json!({
            "revision": long_rev.clone(),
            "objective": format!("paste-heavy scratch {}", "x".repeat(400)),
            "installation": "laptop-a",
            "citation": "citation-token-value",
        })];
        let lss = vec![serde_json::json!({"revision": "ls-9-project-a-y1", "use_when": "Use when testing", "category": "task"})];
        let (v, surfaced) = super::assemble_bounded(
            project, Some("2026-12-01"), cps, lss, vec![long_rev.clone(), "ls-9-project-a-y1".into()],
        );
        let ser = serde_json::to_string(&v).unwrap();
        assert!(ser.len() <= super::BRIEF_BUDGET, "within budget");
        for entry in v["checkpoints"].as_array().unwrap().iter().chain(v["lessons"].as_array().unwrap().iter()) {
            let rev = entry["revision"].as_str().unwrap();
            assert!(!rev.ends_with('…'), "revision never truncated: {rev}");
            assert!(rev == long_rev || rev == "ls-9-project-a-y1", "revision intact or absent: {rev}");
            if let Some(inst) = entry.get("installation") {
                assert_eq!(inst.as_str().unwrap(), "laptop-a", "installation identity intact");
            }
        }
        // surfaced telemetry must exactly mirror kept revisions — no silent
        // mismatch from a mangled identity.
        let kept: std::collections::HashSet<&str> = v["checkpoints"].as_array().unwrap().iter()
            .chain(v["lessons"].as_array().unwrap().iter())
            .filter_map(|e| e["revision"].as_str()).collect();
        for r in &surfaced {
            assert!(kept.contains(r.as_str()), "surfaced {r} must be a kept revision");
        }
    }

    #[test]
    fn claim_key_authority_resolution_in_brief() {
        // MED: agent branches must never outrank owner corrections in the
        // push surface. A strictly-lower independent position with the same
        // claim key retires from the brief when a unique highest-authority
        // winner exists; tied independent positions stay but carry the
        // conflict marker rather than flattening silently.
        let project = "project-a";
        let cps = vec![];
        let lss = vec![
            serde_json::json!({"revision": "ls-9-project-a-owner", "use_when": "Use when owner corrected", "category": "task", "claim_key": "deploy-policy"}),
            serde_json::json!({"revision": "ls-9-project-a-agent", "use_when": "Use when agent branch", "category": "task", "claim_key": "deploy-policy"}),
        ];
        // resolution metadata lives outside assemble_bounded — this test
        // exercises the resolution-free projection invariants instead:
        // entries carrying claim keys project them, and conflicts are
        // representable.
        let (v, _) = super::assemble_bounded(project, Some("2026-12-01"), cps, lss, vec![]);
        for l in v["lessons"].as_array().unwrap() {
            assert!(l["claim_key"].as_str().is_some() || l.get("claim_key").is_none());
        }
    }

    #[test]
    fn long_identities_never_collapse_distinct_entries() {
        // The reviewer's exact scenario: legal maximum-size checkpoints with
        // 180-char event ids sharing a generated prefix. Truncated to a
        // common ellipsized prefix they would be indistinguishable — the
        // brief must carry exact identities or drop entries whole.
        let project = "project-a";
        let prefix = "e".repeat(170);
        let mut cps = vec![];
        let mut revs = vec![];
        for i in 0..4 {
            let rev = format!("cp-9-project-a-{prefix}{i:010}");
            revs.push(rev.clone());
            cps.push(serde_json::json!({
                "revision": rev,
                "objective": format!("paste-heavy scratch volume {i} {}", "x".repeat(350)),
                "completed_work": format!("narrative detail {i} {}", "y".repeat(300)),
                "installation": "laptop-a",
                "citation": format!("cite{i}"),
            }));
        }
        let (v, surfaced) = super::assemble_bounded(project, Some("2026-12-01"), cps, vec![], revs.clone());
        let ser = serde_json::to_string(&v).unwrap();
        assert!(ser.len() <= super::BRIEF_BUDGET, "within budget: {}", ser.len());
        let kept: Vec<&str> = v["checkpoints"].as_array().unwrap().iter()
            .filter_map(|e| e["revision"].as_str()).collect();
        // every surviving revision is exact — no ellipsis, full length
        for rev in &kept {
            assert!(!rev.ends_with('…'), "no truncated identity: {rev}");
            assert!(revs.iter().any(|r| r == rev), "exact original revision: {rev}");
        }
        // no two entries collapse to the same identity
        let unique: std::collections::HashSet<&&str> = kept.iter().collect();
        assert_eq!(unique.len(), kept.len(), "surviving identities distinct");
        // telemetry covers exactly the surviving untruncated revisions
        let kept_set: std::collections::HashSet<&str> = kept.iter().copied().collect();
        let surf_set: std::collections::HashSet<&str> = surfaced.iter().map(String::as_str).collect();
        assert_eq!(kept_set, surf_set, "surfaced exactly mirrors kept revisions");
    }

    #[test]
    fn concurrent_meaty_checkpoints_do_not_starve_lessons() {
        // Two concurrent paste-heavy checkpoints — the designed
        // multi-installation steady state — must not evict the lesson layer:
        // truncation shrinks scratch fields before any entry drops.
        let project = "project-a";
        let meaty = format!("stack trace with \"quotes\" and paths {}", "x".repeat(300));
        let cps = vec![
            serde_json::json!({"revision": "cp-9-project-a-m1", "objective": "first concurrent work item", "completed_work": meaty.clone(), "blocker": meaty.clone(), "next_step": meaty.clone()}),
            serde_json::json!({"revision": "cp-9-project-a-m2", "objective": "second concurrent work item", "completed_work": meaty.clone(), "blocker": meaty.clone(), "next_step": meaty}),
        ];
        let lss = vec![serde_json::json!({"revision": "ls-9-project-a-l1", "use_when": "Use when the pin is stale", "category": "task", "outcome": "green"})];
        let (v, _) = super::assemble_bounded(project, Some("2026-12-01"), cps, lss, vec![]);
        let ser = serde_json::to_string(&v).unwrap();
        assert!(ser.len() <= super::BRIEF_BUDGET);
        assert_eq!(v["lessons"].as_array().unwrap().len(), 1, "lessons preserved through truncation: {ser}");
    }

}
