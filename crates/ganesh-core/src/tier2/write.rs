//! Tier-2 grounded memory: checkpoints and lessons written through the service
//! boundary with deterministic validation, idempotent event acceptance and
//! mandatory tier-1 grounding. All write logic lives in the core so REST, MCP
//! and capture share one behavior; adapters are thin forwarders.
//!
//! Authority model: agent-written records are authority 0 (provenance
//! agent_reported), strictly below owner corrections (authority >= 1). Agent
//! writes never mutate tier-1 content and never supersede owner corrections.

use crate::store::{certify_embedding_watermark_tx, import_rows_tx, Store};
use rusqlite::params;
use super::*;


/// Validate one support revision reference for a grounded write: the support
/// must exist, be tier-1 (compiled records never ground other records — the
/// chain must bottom out in immutable evidence), and be visible to the
/// writing caller.
pub fn validate_support(store: &Store, sup: &str, caller_projects: &[String]) -> Result<(), Tier2Error> {
    validate_support_in_scope(store, sup, caller_projects, "")
}


/// Scope-aware variant: partial scoped supersession applies only when the
/// read scope matches, so validating only in the broad read misses support
/// dead in exactly the scope the dependent declares. Parity requires
/// eligibility in every read where the dependent can surface — the broad
/// read plus its declared scope.
pub fn validate_support_in_scope(store: &Store, sup: &str, caller_projects: &[String], dep_scope: &str) -> Result<(), Tier2Error> {
    let metas = crate::store::all_revision_meta(store)?;
    // Existence oracle elimination: nonexistent, invisible and unowned
    // targets collapse into ONE opaque error — the response must never
    // disclose whether a private revision exists or which project owns it.
    let unusable = || Tier2Error::Validation(format!("support {sup} is not usable"));
    let Some(meta) = metas.iter().find(|m| m.revision == sup) else {
        return Err(unusable());
    };
    if !crate::store::visible_to(store, meta, caller_projects)? {
        return Err(unusable());
    }
    if crate::store::is_tier2(store, sup)? {
        // Tier-2 supports are a TYPE error, not an existence question — the
        // revision is caller-visible at this point, so naming the constraint
        // discloses nothing. Grounding must bottom out in tier-1 evidence.
        return Err(Tier2Error::Validation(format!(
            "support {sup} is not usable: grounding must bottom out in tier-1 evidence"
        )));
    }
    // Write/read parity on ELIGIBILITY, not merely visibility: the read
    // path grounds dependents only on support that survives the full
    // eligibility analysis — neither superseded, withdrawn or revoked,
    // temporally active, inside scope. A write accepted against already-
    // superseded backing is dead on arrival in every brief, search and
    // citation while capture records accepted_by_service — silent memory
    // loss with a success receipt. The validation context here is the home
    // project at both call sites, so the eligibility computation is exactly
    // the read context the dependent will be evaluated in.
    let as_of = crate::types::now_iso();
    // Broad read first: failure here means the support is superseded,
    // withdrawn, revoked or temporally inactive EVERYWHERE — world-state
    // that may yet change (a correction chain can grow, temporal activity
    // can arrive), so it keeps the opaque ordering-transient template.
    let broad = crate::store::eligible_revisions(store, caller_projects, &as_of, "")?;
    if !broad.contains_key(sup) {
        return Err(unusable());
    }
    if !dep_scope.is_empty() {
        let scoped = crate::store::eligible_revisions(store, caller_projects, &as_of, dep_scope)?;
        if !scoped.contains_key(sup) {
            // The revision is caller-visible and alive in the broad read, so
            // naming the scope-ineligibility discloses nothing the caller
            // cannot already read — and the failure is BYTE-state, not
            // world-state: a support's scope never changes and in-scope
            // supersession never reverses, so no flush ordering can ever
            // resolve it. Classifying this as ordering-transient grounding
            // strands dependents in permanent limbo — retried forever,
            // never dead-lettered, never converging. The distinct message
            // classifies as validation through the existing template shape
            // contract, converting silent limbo into an operator-visible
            // terminal failure for every client, not just consolidators.
            return Err(Tier2Error::Validation(format!(
                "support {sup} is not eligible in dependent scope {dep_scope:?}: support scope must be empty or match the dependent scope, and the support must survive supersession in that scope"
            )));
        }
    }
    Ok(())
}


/// Supersession-target validation enforcing the authority invariant: agent
/// writes never mutate tier-1 and never overwrite owner corrections
/// (authority >= 1). `require_tier2` restricts checkpoint/lesson supersession
/// to same-tier targets; evidence supersedes tier-1 only.
fn validate_supersedes(store: &Store, target: &str, require_tier2: bool, owned: &[String], req_project: &str, expected_kind: Option<&str>) -> Result<(), Tier2Error> {
    let metas = crate::store::all_revision_meta(store)?;
    // Same anti-oracle contract as validate_support: nonexistent, invisible,
    // cross-project and unowned targets are ONE opaque failure. Mutation
    // authority is invisible-resource-indistinguishable — the caller learns
    // nothing about what exists beyond their own writable domain.
    let unusable = || Tier2Error::Validation(format!("supersedes target {target} is not usable"));
    let Some(meta) = metas.iter().find(|m| m.revision == target) else {
        return Err(unusable());
    };
    // Supersession is mutation: the caller must OWN the target's project, and
    // lineage never crosses project boundaries. Visibility of the target —
    // even an explicit audience share — confers no mutation authority, so a
    // writer in project B cannot rewrite project A's history, shared or not.
    if meta.project != req_project || !owned.iter().any(|p| p == &meta.project) {
        return Err(unusable());
    }
    // Non-terminal ancestors are not valid agent supersession targets:
    // superseding a mid-chain revision BRANCHES around whatever corrected
    // it — including owner corrections the agent must never outrank. The
    // legitimate flow supersedes the chain head; branching is an owner
    // privilege exercised through owner corrections, not the agent write
    // path.
    let target_is_superseded: bool = store
        .conn
        .query_row(
            "SELECT 1 FROM revisions WHERE supersedes = ?1 LIMIT 1",
            params![target],
            |_| Ok(()),
        )
        .is_ok();
    if target_is_superseded {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is not the chain head: supersede the terminal revision instead"
        )));
    }
    let tier2 = crate::store::is_tier2(store, target)?;
    if require_tier2 && !tier2 {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is tier-1: agent writes never mutate tier-1"
        )));
    }
    if !require_tier2 && tier2 {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is a tier-2 record: evidence corrects tier-1 only"
        )));
    }
    // Kind continuity: supersession rewrites the history of one memory, so
    // a checkpoint can never retire a lesson nor a lesson a checkpoint.
    // Cross-kind supersession would also corrupt cross-project delivery:
    // checkpoints have no audience, so a checkpoint retiring a shared lesson
    // would retire it at home while it stayed live in every recipient brief.
    if let Some(kind) = expected_kind {
        if let Some((target_kind, _, _, _, _, _)) = crate::store::tier2_meta_row(store, target) {
            if target_kind != kind {
                return Err(Tier2Error::Conflict(format!(
                    "supersedes target {target} is a {target_kind}: {kind} writes correct {kind} lineage only"
                )));
            }
        }
    }
    if meta.authority >= 1 {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is an owner correction (authority {}): owner intervention required",
            meta.authority
        )));
    }
    Ok(())
}


/// Write the inline-evidence rows inside an open transaction: one tier-1
/// revision in the caller's project, carrying the excerpt verbatim.
pub(crate) fn write_inline_evidence_tx(
    tx: &rusqlite::Connection,
    ev: &InlineEvidence,
    event_id: &str,
    project: &str,
    actor: &str,
) -> Result<String, Tier2Error> {
    // Inline evidence is held to the same chronology boundary as direct
    // evidence writes.
    resolve_occurred_at(&Some(ev.occurred_at.clone()))?;

    if !nonempty(&ev.text) {
        return Err(Tier2Error::Validation("inline evidence text must be non-empty".into()));
    }
    let revision = composed_id("ev", project, event_id);
    let occurred = if nonempty(&ev.occurred_at) {
        ev.occurred_at.clone()
    } else {
        crate::types::now_iso()
    };
    let title = if nonempty(&ev.title) { ev.title.clone() } else { format!("inline evidence {event_id}") };
    let stype = if nonempty(&ev.source_type) { ev.source_type.clone() } else { "log".to_string() };
    let bytes = ev.text.as_bytes().to_vec();
    // Project-namespaced like the revision ids: event ids are unique only
    // per project, so a bare inline-<event> article would still collide
    // cross-project through service composition itself — the reserved
    // prefix alone cannot close that, only namespacing can.
    let article = composed_id("inline", project, event_id);
    validate_article_namespace_tx(tx, &article, project)?;
    let mut entry = base_entry(
        &article, &title, &revision, &bytes, project, "", &stype, &occurred, actor,
    );
    entry.supports = vec![];
    import_rows_tx(tx, &entry, &bytes, Some(("evidence", &format!("{actor}: inline evidence for {event_id}"))))?;
    Ok(revision)
}


// ---------------------------------------------------------------------------
// POST /v1/evidence — tier-1 verbatim episode ingestion
// ---------------------------------------------------------------------------

pub fn write_evidence(store: &mut Store, spec: &EvidenceSpec, actor: &str, owned: &[String], caller_projects: &[String]) -> Result<WriteReceipt, Tier2Error> {
    if !valid_event_id(&spec.event_id) {
        return Err(Tier2Error::Validation("event_id must be non-empty, <= 200 chars, [A-Za-z0-9._-]".into()));
    }
    if crate::store::project_name_invalid(&spec.project) {
        return Err(Tier2Error::Validation("project names must not contain commas".into()));
    }
    if !owned.iter().any(|p| p == &spec.project) {
        return Err(Tier2Error::Ownership(format!("caller does not own project {}", spec.project)));
    }
    for (field, v) in [("article_id", &spec.article_id), ("title", &spec.title), ("occurred_at", &spec.occurred_at), ("text", &spec.text)] {
        if !nonempty(v) {
            return Err(Tier2Error::Validation(format!("{field} must be non-empty")));
        }
    }
    // Same write boundary as checkpoints/lessons: garbage chronology must
    // never flow into embedding context headers or inspection surfaces, and
    // far-future event times are semantically incoherent for evidence of
    // something that already happened.
    resolve_occurred_at(&Some(spec.occurred_at.clone()))?;
    validate_article_namespace(store, &spec.article_id, &spec.project, false)?;
    let revision = composed_id("ev", &spec.project, &spec.event_id);
    let hash = hash_fields(&[
        "evidence", &spec.event_id, &spec.article_id, &spec.title, &spec.project, &spec.scope,
        &spec.source_type, &spec.occurred_at, &spec.text,
        spec.supersedes.as_deref().unwrap_or(""), &spec.supersede_mode, &spec.claim_key,
    ]);
    if let Some(existing) = idempotency_check(store, &spec.project, &spec.event_id, &hash)? {
        return Ok(WriteReceipt { status: "already_accepted".into(), event_id: spec.event_id.clone(), revision: existing.clone(), citation: first_citation(&existing) , evidence_revision: None });
    }
    if let Some(target) = spec.supersedes.as_deref().filter(|t| !t.is_empty()) {
        validate_supersedes(store, target, false, owned, &spec.project, None)?;
    }
    let bytes = spec.text.as_bytes().to_vec();
    let stype = if nonempty(&spec.source_type) { spec.source_type.clone() } else { "log".to_string() };
    let mut entry = base_entry(
        &spec.article_id, &spec.title, &revision, &bytes, &spec.project, &spec.scope, &stype, &spec.occurred_at, actor,
    );
    entry.supersedes = spec.supersedes.clone().filter(|s| !s.is_empty());
    entry.supersede_mode = if entry.supersedes.is_some() {
        if spec.supersede_mode.is_empty() { "full".to_string() } else { spec.supersede_mode.clone() }
    } else {
        String::new()
    };
    entry.claim_key = spec.claim_key.clone();
    // Import-level validation: revision-id freshness, digest, lifecycle dates.
    validate_importable(store, &entry, &bytes)?;
    let detail = format!("{actor}: evidence event {}", spec.event_id);
    let tx = store.conn.transaction()?;
    import_rows_tx(&tx, &entry, &bytes, Some(("evidence", &detail)))?;
    record_idempotency(&tx, &spec.project, &spec.event_id, &hash, &revision)?;
    certify_embedding_watermark_tx(&tx, &[&revision])?;
    tx.commit()?;
    store.note_content_mutation();
    let _ = caller_projects;
    Ok(WriteReceipt { status: "accepted".into(), event_id: spec.event_id.clone(), revision: revision.clone(), citation: first_citation(&revision) , evidence_revision: None })
}


pub fn write_checkpoint(store: &mut Store, spec: &CheckpointSpec, actor: &str, owned: &[String], _caller_projects: &[String]) -> Result<WriteReceipt, Tier2Error> {
    if !valid_event_id(&spec.event_id) {
        return Err(Tier2Error::Validation("event_id must be non-empty, <= 200 chars, [A-Za-z0-9._-]".into()));
    }
    if crate::store::project_name_invalid(&spec.project) {
        return Err(Tier2Error::Validation("project names must not contain commas".into()));
    }
    if !owned.iter().any(|p| p == &spec.project) {
        return Err(Tier2Error::Ownership(format!("caller does not own project {}", spec.project)));
    }
    if !nonempty(&spec.objective) {
        return Err(Tier2Error::Validation("objective must be non-empty".into()));
    }
    // Field-level byte caps at write time: the compact-brief budget is a
    // hard invariant, and uncapped fields would force the read path to
    // truncate owner-meaningful content. Same anti-bloat rationale as the
    // lesson body cap.
    for (field, v) in [
        ("objective", Some(&spec.objective)),
        ("completed_work", spec.completed_work.as_ref()),
        ("last_verified_action", spec.last_verified_action.as_ref()),
        ("blocker", spec.blocker.as_ref()),
        ("next_step", spec.next_step.as_ref()),
        ("workspace_rev", spec.workspace_rev.as_ref()),
    ] {
        if let Some(v) = v {
            if v.len() > TIER2_FIELD_CAP {
                return Err(Tier2Error::Validation(format!(
                    "{field} is {} bytes, exceeding the {TIER2_FIELD_CAP}-byte field cap: distill and link evidence for detail",
                    v.len()
                )));
            }
        }
    }
    if !valid_status(&spec.verification_status) {
        return Err(Tier2Error::Validation(format!(
            "verification_status must be one of {}", VALID_STATUSES.join("|")
        )));
    }
    let revision = composed_id("cp", &spec.project, &spec.event_id);
    let hash = canonical_hash("checkpoint", serde_json::json!({
        "event_id": spec.event_id, "project": spec.project, "scope": spec.scope,
        "objective": spec.objective,
        "completed_work": spec.completed_work, "last_verified_action": spec.last_verified_action,
        "blocker": spec.blocker, "next_step": spec.next_step, "workspace_rev": spec.workspace_rev,
        "verification_status": spec.verification_status,
        "occurred_at": spec.occurred_at,
        "supports": sorted_copy(&spec.supports),
        "supersedes": spec.supersedes,
        "inline_evidence": inline_evidence_json(&spec.inline_evidence),
    }));
    if let Some(existing) = idempotency_check(store, &spec.project, &spec.event_id, &hash)? {
        return Ok(WriteReceipt { status: "already_accepted".into(), event_id: spec.event_id.clone(), revision: existing.clone(), citation: first_citation(&existing) , evidence_revision: spec.inline_evidence.as_ref().map(|_| composed_id("ev", &spec.project, &spec.event_id)) });
    }
    // Checkpoints are project-local (no audience), so cross-project grounding
    // never applies; observed status does.
    require_grounding(store, &spec.verification_status, false, &spec.supports, &spec.inline_evidence, &spec.project, &spec.scope)?;
    if let Some(target) = spec.supersedes.as_deref().filter(|t| !t.is_empty()) {
        validate_supersedes(store, target, true, owned, &spec.project, Some("checkpoint"))?;
    }

    let text = render_checkpoint(spec);
    if text.len() > LESSON_BODY_CAP {
        return Err(Tier2Error::Validation(format!(
            "checkpoint body {} bytes exceeds the {}-byte cap: distill and link evidence for detail",
            text.len(), LESSON_BODY_CAP
        )));
    }
    let bytes = text.as_bytes().to_vec();
    let occurred = resolve_occurred_at(&spec.occurred_at)?;
    let revision_clone = revision.clone();
    let mut entry = base_entry(
        &format!("cp-{project}", project = spec.project),
        &format!("Checkpoint — {}", spec.project),
        &revision_clone, &bytes, &spec.project, &spec.scope, "checkpoint", &occurred, actor,
    );
    entry.supersedes = spec.supersedes.clone().filter(|s| !s.is_empty());
    entry.supersede_mode = if entry.supersedes.is_some() { "full".to_string() } else { String::new() };
    // Supports: validated external refs plus the inline evidence revision when present.
    let mut supports = spec.supports.clone();
    if spec.inline_evidence.is_some() {
        supports.push(composed_id("ev", &spec.project, &spec.event_id));
    }
    entry.supports = supports;
    validate_importable(store, &entry, &bytes)?;

    let payload = checkpoint_payload_json(spec);
    let detail = format!("{actor}: checkpoint event {}", spec.event_id);
    let tx = store.conn.transaction()?;
    if let Some(ev) = &spec.inline_evidence {
        write_inline_evidence_tx(&tx, ev, &spec.event_id, &spec.project, actor)?;
    }
    import_rows_tx(&tx, &entry, &bytes, Some(("checkpoint", &detail)))?;
    tx.execute(
        "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES (?1, 'checkpoint', 'checkpoint', '', '', ?2, ?3)",
        params![revision, spec.verification_status, payload],
    )?;
    record_idempotency(&tx, &spec.project, &spec.event_id, &hash, &revision)?;
    {
        let ev_rev = spec.inline_evidence.as_ref().map(|_| composed_id("ev", &spec.project, &spec.event_id));
        let mut tx_revs: Vec<&str> = vec![revision.as_str()];
        if let Some(ev) = &ev_rev {
            tx_revs.push(ev.as_str());
        }
        certify_embedding_watermark_tx(&tx, &tx_revs)?;
    }
    tx.commit()?;
    store.note_content_mutation();
    Ok(WriteReceipt { status: "accepted".into(), event_id: spec.event_id.clone(), revision: revision.clone(), citation: first_citation(&revision) , evidence_revision: spec.inline_evidence.as_ref().map(|_| composed_id("ev", &spec.project, &spec.event_id)) })
}


pub fn write_lesson(store: &mut Store, spec: &LessonSpec, actor: &str, owned: &[String], _caller_projects: &[String]) -> Result<WriteReceipt, Tier2Error> {
    if !valid_event_id(&spec.event_id) {
        return Err(Tier2Error::Validation("event_id must be non-empty, <= 200 chars, [A-Za-z0-9._-]".into()));
    }
    if crate::store::project_name_invalid(&spec.project) {
        return Err(Tier2Error::Validation("project names must not contain commas".into()));
    }
    if !owned.iter().any(|p| p == &spec.project) {
        return Err(Tier2Error::Ownership(format!("caller does not own project {}", spec.project)));
    }
    if !VALID_CATEGORIES.contains(&spec.category.as_str()) {
        return Err(Tier2Error::Validation(format!(
            "category must be one of {}", VALID_CATEGORIES.join("|")
        )));
    }
    // FrontierMemory 1.0: imperative triggers load, passive summaries are
    // ignored. The trigger is enforced in its documented form.
    let uw = spec.use_when.trim();
    if uw.is_empty() || !uw.to_ascii_lowercase().starts_with("use when") {
        return Err(Tier2Error::Validation(
            "use_when must be a non-empty imperative trigger of the form \"Use when...\"".into(),
        ));
    }
    // Per-field byte caps match checkpoints exactly: the hard brief budget
    // is enforced at write time, not by read-path truncation of meaningful
    // content. The 1,200-byte body cap still applies on top.
    for (field, v) in [
        ("use_when", &spec.use_when),
        ("check_locally", &spec.check_locally),
        ("what_was_tried", &spec.what_was_tried),
        ("outcome", &spec.outcome),
    ] {
        if !nonempty(v) {
            return Err(Tier2Error::Validation(format!("{field} must be non-empty")));
        }
        if v.len() > TIER2_FIELD_CAP {
            return Err(Tier2Error::Validation(format!(
                "{field} is {} bytes, exceeding the {TIER2_FIELD_CAP}-byte field cap: distill and link evidence for detail",
                v.len()
            )));
        }
    }
    if spec.scope.trim().is_empty() {
        return Err(Tier2Error::Validation("scope must be non-empty (use a project or applicability label)".into()));
    }
    if !valid_status(&spec.verification_status) {
        return Err(Tier2Error::Validation(format!(
            "verification_status must be one of {}", VALID_STATUSES.join("|")
        )));
    }
    let text = render_lesson(spec);
    if text.len() > LESSON_BODY_CAP {
        return Err(Tier2Error::Validation(format!(
            "lesson body {} bytes exceeds the {}-byte cap: distill the trigger and conditions, link evidence for detail",
            text.len(), LESSON_BODY_CAP
        )));
    }
    let revision = composed_id("ls", &spec.project, &spec.event_id);
    let hash = canonical_hash("lesson", serde_json::json!({
        "event_id": spec.event_id, "project": spec.project,
        "audience": sorted_copy(&spec.audience),
        "category": spec.category, "scope": spec.scope,
        "use_when": spec.use_when, "check_locally": spec.check_locally,
        "what_was_tried": spec.what_was_tried, "outcome": spec.outcome,
        "verification_status": spec.verification_status,
        "occurred_at": spec.occurred_at,
        "supports": sorted_copy(&spec.supports),
        "supersedes": spec.supersedes, "claim_key": spec.claim_key,
        "inline_evidence": inline_evidence_json(&spec.inline_evidence),
    }));
    if let Some(existing) = idempotency_check(store, &spec.project, &spec.event_id, &hash)? {
        return Ok(WriteReceipt { status: "already_accepted".into(), event_id: spec.event_id.clone(), revision: existing.clone(), citation: first_citation(&existing) , evidence_revision: spec.inline_evidence.as_ref().map(|_| composed_id("ev", &spec.project, &spec.event_id)) });
    }
    let cross_project = !spec.audience.is_empty();
    require_grounding(store, &spec.verification_status, cross_project, &spec.supports, &spec.inline_evidence, &spec.project, &spec.scope)?;
    if let Some(target) = spec.supersedes.as_deref().filter(|t| !t.is_empty()) {
        validate_supersedes(store, target, true, owned, &spec.project, Some("lesson"))?;
    }

    let occurred = resolve_occurred_at(&spec.occurred_at)?;
    let bytes = text.as_bytes().to_vec();
    let mut entry = base_entry(
        &format!("ls-{project}", project = spec.project),
        &format!("Lesson ({})", spec.category),
        &revision, &bytes, &spec.project, &spec.scope, "lesson", &occurred, actor,
    );
    if spec.audience.iter().any(|p| crate::store::project_name_invalid(p)) {
        return Err(Tier2Error::Validation("audience project names must not contain commas".into()));
    }
    entry.audience = spec.audience.join(",");
    entry.supersedes = spec.supersedes.clone().filter(|s| !s.is_empty());
    entry.supersede_mode = if entry.supersedes.is_some() { "full".to_string() } else { String::new() };
    entry.claim_key = spec.claim_key.clone();
    let mut supports = spec.supports.clone();
    if spec.inline_evidence.is_some() {
        supports.push(composed_id("ev", &spec.project, &spec.event_id));
    }
    entry.supports = supports;
    validate_importable(store, &entry, &bytes)?;

    let payload = lesson_payload_json(spec);
    let detail = format!("{actor}: lesson event {}", spec.event_id);
    let tx = store.conn.transaction()?;
    if let Some(ev) = &spec.inline_evidence {
        write_inline_evidence_tx(&tx, ev, &spec.event_id, &spec.project, actor)?;
    }
    import_rows_tx(&tx, &entry, &bytes, Some(("lesson", &detail)))?;
    tx.execute(
        "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES (?1, 'lesson', ?2, ?3, ?4, ?5, ?6)",
        params![revision, spec.category, spec.use_when.trim(), spec.check_locally.trim(), spec.verification_status, payload],
    )?;
    record_idempotency(&tx, &spec.project, &spec.event_id, &hash, &revision)?;
    {
        let ev_rev = spec.inline_evidence.as_ref().map(|_| composed_id("ev", &spec.project, &spec.event_id));
        let mut tx_revs: Vec<&str> = vec![revision.as_str()];
        if let Some(ev) = &ev_rev {
            tx_revs.push(ev.as_str());
        }
        certify_embedding_watermark_tx(&tx, &tx_revs)?;
    }
    tx.commit()?;
    store.note_content_mutation();
    Ok(WriteReceipt { status: "accepted".into(), event_id: spec.event_id.clone(), revision: revision.clone(), citation: first_citation(&revision) , evidence_revision: spec.inline_evidence.as_ref().map(|_| composed_id("ev", &spec.project, &spec.event_id)) })
}


/// Grounding decision shared by checkpoints and lessons: writes claiming
/// observed reality, and every cross-project publication, must anchor to
/// tier-1 evidence — either pre-existing visible supports or inline evidence
/// imported atomically. Anything else is an ungrounded assertion.
pub(crate) fn require_grounding(
    store: &Store,
    verification_status: &str,
    cross_project: bool,
    supports: &[String],
    inline: &Option<InlineEvidence>,
    home_project: &str,
    dep_scope: &str,
) -> Result<(), Tier2Error> {
    // Write-time visibility must match read-time semantics: home-grounding is
    // computed in the home-project-only context, so a support the home
    // project cannot see would produce a record that is accepted yet dead on
    // arrival — never surfacing in any brief, search or citation. The
    // audience-share mechanism exists for exactly the legitimate case: share
    // the evidence to the home project first.
    let home_context = [home_project.to_string()];
    let required = verification_status == "observed" || cross_project;
    if !required {
        // Even when optional, supplied supports are validated — a dangling or
        // invisible reference is never silently recorded.
        for sup in supports {
            validate_support_in_scope(store, sup, &home_context, dep_scope)?;
        }
        return Ok(());
    }
    if supports.is_empty() && inline.is_none() {
        return Err(Tier2Error::Validation(format!(
            "ungrounded write: verification_status={verification_status}{} requires at least one tier-1 support or inline evidence",
            if cross_project { " with cross-project audience" } else { "" }
        )));
    }
    for sup in supports {
        validate_support_in_scope(store, sup, &home_context, dep_scope)?;
    }
    Ok(())
}
