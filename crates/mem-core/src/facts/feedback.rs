//! Split feedback write boundary. Two strictly separated kinds:
//!
//! - `ranking` feedback is a bounded retrieval tie-breaker (clamped to
//!   [-4.5, +4.5]) that can never override factual truth, as_of, visibility,
//!   revocation, abstention or conflicts — it only reorders what belief
//!   resolution already admitted.
//! - `belief` feedback is owner-only truth maintenance: every action bottoms
//!   out in grounded Tier-1 evidence (or, for retract, a reversible audit
//!   record) and enters the same deterministic assertion pipeline as any
//!   other write. Ungrounded payloads are rejected, never partially applied.

use rusqlite::params;

use crate::store::{Store, StoreError};
use crate::types::now_rfc3339;

use super::edges::{edge_id_for, upsert_fact_edge_tx, FactEdgeSpec};
use super::ground::validate_supports;
use super::write::upsert_fact_tx;
use super::{invalid_fact, invalid_fact_notfound};
use super::{FactSupportInput, FactWriteSpec};

pub const RANKING_BIAS_STEP: f64 = 1.5;
pub const RANKING_BIAS_CLAMP: f64 = 4.5;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind")]
pub enum FeedbackRequest {
    #[serde(rename = "ranking")]
    Ranking {
        project: String,
        /// fact | passage
        target_kind: String,
        target_id: String,
        /// helpful | irrelevant
        signal: String,
        #[serde(default)]
        scope: String,
    },
    #[serde(rename = "belief")]
    Belief {
        project: String,
        fact_id: String,
        /// confirm | dispute | correct | retract
        action: String,
        #[serde(default)]
        object_text: Option<String>,
        #[serde(default)]
        valid_from: Option<String>,
        #[serde(default)]
        supports: Vec<FactSupportInput>,
        #[serde(default)]
        support_groups: Vec<Vec<FactSupportInput>>,
        #[serde(default)]
        reason: String,
    },
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FeedbackReceipt {
    pub status: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bias: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fact_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_id: Option<String>,
}

/// Column bundle mirroring the `facts` row shape feedback needs, named so
/// destructuring sites cannot silently transpose positional fields.
struct FactBrief {
    project: String,
    subject_entity_id: String,
    predicate: String,
    object_text: String,
    slot_cardinality: String,
    scope: Option<String>,
    fact_semantics: String,
    valid_from: String,
    object_entity_id: Option<String>,
}

fn fact_row_brief(store: &Store, fact_id: &str) -> Result<Option<FactBrief>, StoreError> {
    match store.conn.query_row(
        "SELECT project, subject_entity_id, predicate, object_text, slot_cardinality, scope, fact_semantics, valid_from, object_entity_id FROM facts WHERE fact_id = ?1",
        params![fact_id],
        |r| Ok(FactBrief {
            project: r.get(0)?,
            subject_entity_id: r.get(1)?,
            predicate: r.get(2)?,
            object_text: r.get(3)?,
            slot_cardinality: r.get(4)?,
            scope: r.get(5)?,
            fact_semantics: r.get(6)?,
            valid_from: r.get(7)?,
            object_entity_id: r.get(8)?,
        }),
    ) {
        Ok(row) => Ok(Some(row)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Clamp the aggregate signal sum strictly into [-4.5, +4.5].
pub(crate) fn clamp_bias(sum: f64) -> f64 {
    sum.clamp(-RANKING_BIAS_CLAMP, RANKING_BIAS_CLAMP)
}

/// Scope visibility rule shared by both bias readers: unscoped reads
/// aggregate unscoped feedback only; scoped reads aggregate unscoped
/// feedback plus feedback recorded in their own scope. Feedback recorded in
/// one scope can never bleed into another scope or into unscoped reads.
const BIAS_SCOPE_FILTER: &str = "(scope = '' OR (?5 != '' AND LOWER(scope) = LOWER(?5)))";

/// Current clamped bias for one target — the sum of all signals in its
/// project, squashed into the hard bound. The aggregate can never grow past
/// the clamp, so feedback volume alone cannot overwhelm retrieval evidence.
pub(crate) fn bias_for(store: &Store, project: &str, target_kind: &str, target_id: &str, scope: &str) -> Result<f64, StoreError> {
    let sum: f64 = store.conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(CASE signal WHEN 'helpful' THEN ?4 WHEN 'irrelevant' THEN -?4 ELSE 0 END), 0.0)
             FROM ranking_feedback WHERE project = ?1 AND target_kind = ?2 AND target_id = ?3 AND {BIAS_SCOPE_FILTER}"
        ),
        params![project, target_kind, target_id, RANKING_BIAS_STEP, scope],
        |r| r.get(0),
    )?;
    Ok(clamp_bias(sum))
}

/// Every clamped fact bias visible to the given projects in the given read
/// scope, loaded once per snapshot under the store lock. RANKING_BIAS_STEP
/// is bound as a parameter here exactly as in `bias_for` — one constant is
/// the single source of truth for the bias magnitude.
pub(crate) fn fact_biases(store: &Store, caller_projects: &[String], scope: &str) -> Result<std::collections::HashMap<String, f64>, StoreError> {
    let mut out = std::collections::HashMap::new();
    if caller_projects.is_empty() {
        return Ok(out);
    }
    // Strictly positional anonymous placeholders: mixing anonymous `?` with
    // numbered `?NNN` is unsound because SQLite numbers anonymous parameters
    // one past the highest index seen so far in scan order — the project
    // marks landed on the scope index at best and blew past the bound count
    // for multi-project callers at worst. Here binding order is exactly
    // appearance order: step, step, projects..., scope, scope.
    let marks = caller_projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut stmt = store.conn.prepare(&format!(
        "SELECT target_id, COALESCE(SUM(CASE signal WHEN 'helpful' THEN ? WHEN 'irrelevant' THEN -? ELSE 0 END), 0.0)
         FROM ranking_feedback WHERE target_kind = 'fact' AND project IN ({marks})
           AND (scope = '' OR (? != '' AND LOWER(scope) = LOWER(?)))
         GROUP BY target_id"
    ))?;
    let mut bound: Vec<rusqlite::types::Value> = Vec::new();
    bound.push(rusqlite::types::Value::Real(RANKING_BIAS_STEP));
    bound.push(rusqlite::types::Value::Real(RANKING_BIAS_STEP));
    for project in caller_projects {
        bound.push(rusqlite::types::Value::Text(project.clone()));
    }
    bound.push(rusqlite::types::Value::Text(scope.to_string()));
    bound.push(rusqlite::types::Value::Text(scope.to_string()));
    let rows = stmt.query_map(rusqlite::params_from_iter(bound.iter()), |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
    })?;
    for row in rows {
        let (id, sum) = row?;
        out.insert(id, clamp_bias(sum));
    }
    Ok(out)
}

/// Ranking feedback write: authenticated-project callers only (enforced by
/// the server layer); the target must exist inside the project. This path
/// records preference evidence only — it can never create, alter or withdraw
/// a belief.
pub fn submit_ranking_feedback(
    store: &mut Store,
    project: &str,
    target_kind: &str,
    target_id: &str,
    signal: &str,
    scope: &str,
    actor: &str,
) -> Result<FeedbackReceipt, StoreError> {
    if target_kind != "fact" {
        // Honest surface: passage retrieval never reads ranking feedback, so
        // accepting passage feedback would silently no-op. Reject it instead
        // of recording a lie.
        return Err(invalid_fact("ranking feedback currently supports target_kind 'fact' only"));
    }
    if !matches!(signal, "helpful" | "irrelevant") {
        return Err(invalid_fact(format!("invalid signal {signal:?}: expected helpful|irrelevant")));
    }
    let exists = match target_kind {
        "fact" => store.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM facts WHERE fact_id = ?1 AND project = ?2)",
            params![target_id, project], |r| r.get::<_, bool>(0))?,
        _ => store.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM passages p JOIN revisions r ON p.revision = r.revision
             WHERE p.id = ?1 AND r.project = ?2)",
            params![target_id, project], |r| r.get::<_, bool>(0))?,
    };
    if !exists {
        return Err(invalid_fact_notfound(format!("{target_kind} {target_id} does not exist in project {project:?}")));
    }
    let tx = store.conn.transaction()?;
    tx.execute(
        "INSERT INTO ranking_feedback (project, target_kind, target_id, signal, scope, actor, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![project, target_kind, target_id, signal, scope, actor, now_rfc3339()],
    )?;
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'feedback', '', ?2)",
        params![now_rfc3339(), format!("ranking {signal} on {target_kind} {target_id} in {project} by {actor}")],
    )?;
    tx.commit()?;
    store.note_content_mutation();
    let bias = bias_for(store, project, target_kind, target_id, scope)?;
    Ok(FeedbackReceipt {
        status: "recorded".to_string(),
        kind: "ranking".to_string(),
        bias: Some(bias),
        fact_id: None,
        edge_id: None,
    })
}

/// Deterministic feedback idempotency identity. Pure extraction of the
/// derivation that has always lived inline at the write-spec construction —
/// the salt and truncation are byte-identical.
pub(crate) fn feedback_idempotency_key(key_material: &str, support_material: &str) -> String {
    // FROZEN v1 wire/storage format salt — must remain byte-identical forever.
    format!("feedback-{}", &crate::citation::sha256_hex(
        format!("ganesh-feedback-v1|{key_material}|{support_material}").as_bytes())[..24])
}

fn feedback_write_spec(
    store: &Store,
    fact_id: &str,
    key_suffix: &str,
    object_text: &str,
    valid_from: &str,
    supports: Vec<FactSupportInput>,
    support_groups: Vec<Vec<FactSupportInput>>,
) -> Result<FactWriteSpec, StoreError> {
    let Some(brief) = fact_row_brief(store, fact_id)? else {
        return Err(invalid_fact(format!("fact {fact_id} does not exist")));
    };
    let subject = store.conn.query_row(
        "SELECT canonical_name FROM entities WHERE entity_id = ?1", params![brief.subject_entity_id], |r| r.get::<_, String>(0),
    ).unwrap_or_else(|_| brief.subject_entity_id.clone());
    let key_material = format!("{fact_id}|{key_suffix}|{object_text}|{valid_from}");
    // Idempotency must reflect the evidence, so two disputes with different
    // spans are distinct writes while exact replays collapse.
    // Canonical flattened evidence: independent spans and conjunctive
    // support groups both contribute, so two feedback writes differing only
    // in their support_groups never collide on the idempotency key.
    let mut flat: Vec<String> = supports
        .iter()
        .map(|s| format!("i:{}:{}:{}", s.passage_id, s.span_start, s.span_end))
        .collect();
    for (gi, group) in support_groups.iter().enumerate() {
        for s in group {
            flat.push(format!("g{gi}:{}:{}:{}", s.passage_id, s.span_start, s.span_end));
        }
    }
    flat.sort();
    let support_material: String = flat.join(",");
    let key = feedback_idempotency_key(&key_material, &support_material);
    // Confirmations reinforce exactly the target's belief: the resolved
    // object entity identity carries over (by canonical name, so resolution
    // is stable) instead of being silently dropped. Corrections and disputes
    // assert new values whose entity identity cannot be assumed.
    let object_entity = if key_suffix == "confirm" {
        brief.object_entity_id.and_then(|id| {
            store.conn.query_row(
                "SELECT canonical_name FROM entities WHERE entity_id = ?1", params![id], |r| r.get::<_, String>(0),
            ).ok()
        })
    } else {
        None
    };
    Ok(FactWriteSpec {
        idempotency_key: key,
        project: brief.project,
        scope: brief.scope.unwrap_or_default(),
        subject,
        subject_aliases: vec![],
        entity_kind: "other".to_string(),
        predicate: brief.predicate,
        object_text: object_text.to_string(),
        object_entity,
        object_entity_aliases: vec![],
        slot_cardinality: brief.slot_cardinality,
        valid_from: Some(valid_from.to_string()),
        authority: 0,
        extractor_id: "feedback".to_string(),
        tags: vec![],
        // Preserve the fact's semantics so confirming an episode merges
        // into the episodic series instead of inserting a stray membership.
        fact_semantics: brief.fact_semantics,
        supports,
        support_groups,
    })
}

/// True when the fact currently carries an active retraction record.
#[allow(dead_code)]
pub(crate) fn retraction_active(store: &Store, fact_id: &str) -> Result<bool, StoreError> {
    Ok(store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM fact_retractions WHERE fact_id = ?1)", [fact_id], |r| r.get::<_, bool>(0),
    )?)
}

/// Restoration path shared with ordinary writes: any accepted grounded write
/// that merges into a retracted fact lifts the retraction, because fresh
/// eligible evidence is exactly the reversal the audit record anticipates.
pub(crate) fn clear_retraction_tx(conn: &rusqlite::Connection, fact_id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM fact_retractions WHERE fact_id = ?1", [fact_id])?;
    Ok(())
}

/// Owner-only belief feedback. Every action is atomic with its audit event:
/// confirm/correct/dispute require grounded Tier-1 support and enter normal
/// temporal truth maintenance; retract records a reversible withdrawal that
/// never touches immutable passages.
#[allow(clippy::too_many_arguments)]
pub fn submit_belief_feedback(
    store: &mut Store,
    project: &str,
    fact_id: &str,
    action: &str,
    object_text: Option<&str>,
    valid_from: Option<&str>,
    supports: Vec<FactSupportInput>,
    support_groups: Vec<Vec<FactSupportInput>>,
    reason: &str,
    actor: &str,
) -> Result<FeedbackReceipt, StoreError> {
    let Some(target_brief) = fact_row_brief(store, fact_id)? else {
        return Err(invalid_fact_notfound(format!("fact {fact_id} does not exist in project {project:?}")));
    };
    if target_brief.project != project {
        return Err(invalid_fact_notfound(format!("fact {fact_id} does not exist in project {project:?}")));
    }
    match action {
        "confirm" | "correct" | "dispute" => {
            if supports.is_empty() && support_groups.is_empty() {
                return Err(invalid_fact(format!(
                    "ungrounded {action}: belief feedback requires Tier-1 supports or support_groups"
                )));
            }
            let (object, vf) = match action {
                "confirm" => {
                    let confirm_brief = fact_row_brief(store, fact_id)?.unwrap();
                    // Episode confirmations reinforce THE occurrence: an
                    // omitted valid_from defaults to the episode's own
                    // occurrence date (not now), and an explicit mismatch is
                    // rejected — a different date is a different visit,
                    // never a confirmation of this one.
                    let fact_semantics = confirm_brief.fact_semantics.as_str();
                    let target_valid_from = confirm_brief.valid_from.as_str();
                    let vf = match valid_from {
                        None if fact_semantics == "episode" => target_valid_from.to_string(),
                        None => crate::types::now_iso(),
                        Some(provided) => {
                            let mismatched = fact_semantics == "episode"
                                && match (super::unix_seconds_from_iso(provided), super::unix_seconds_from_iso(target_valid_from)) {
                                    (Some(a), Some(b)) => a != b,
                                    _ => provided != target_valid_from,
                                };
                            if mismatched {
                                return Err(invalid_fact(format!(
                                    "confirming an episode must match its occurrence date {target_valid_from:?}, got {provided:?}"
                                )));
                            }
                            provided.to_string()
                        }
                    };
                    (confirm_brief.object_text, vf)
                }
                _ => {
                    let Some(object) = object_text else {
                        return Err(invalid_fact(format!("{action} requires object_text")));
                    };
                    let vf = valid_from.map(str::to_string).unwrap_or_else(crate::types::now_iso);
                    (object.to_string(), vf)
                }
            };
            // Same chronology acceptance as the write path: plain calendar
            // dates and full RFC3339 timestamps are both valid truth times.
            if super::unix_seconds_from_iso(&vf).is_none() {
                return Err(invalid_fact(format!("valid_from must be YYYY-MM-DD or RFC3339, got {vf:?}")));
            }
            let spec = feedback_write_spec(store, fact_id, action, &object, &vf, supports, support_groups)?;
            // ONE atomic transaction: the fact write, the optional lineage
            // edge and the feedback audit record commit together or roll
            // back completely — a failed edge or audit insert can never
            // leave a half-applied belief mutation behind. Support
            // validation is read-only over immutable rows the transaction
            // never mutates, so it runs before the transaction opens.
            let validated = validate_supports(store, &spec)?;
            let tx = store.conn.transaction()?;
            let receipt = (|| {
                // Confirmation pins the exact target fact: duplicate
                // resolution never gets a chance to redirect the write into
                // a same-name fact resolved to a different entity.
                let write_target = if action == "confirm" {
                    super::write::WriteTarget::ConfirmExisting(fact_id)
                } else {
                    super::write::WriteTarget::Upsert
                };
                let (receipt, effects) = upsert_fact_tx(&tx, &spec, &validated, write_target)?;
                // confirm folds into the SAME fact (same object); correct and
                // dispute are competing assertions in the slot. correct/dispute
                // additionally record the explicit edge lineage.
                let mut edge_id = None;
                let mut edge_changed = false;
                if matches!(action, "correct" | "dispute") && receipt.fact_id != fact_id {
                    let edge_type = if action == "correct" { super::truth::EdgeKind::Corrects.as_str() } else { super::truth::EdgeKind::Contradicts.as_str() };
                    let edge = upsert_fact_edge_tx(&tx, &FactEdgeSpec {
                        project: project.to_string(),
                        from_fact_id: receipt.fact_id.clone(),
                        to_fact_id: fact_id.to_string(),
                        edge_type: edge_type.to_string(),
                        revision: String::new(),
                    })?;
                    edge_changed = edge.status == "inserted";
                    edge_id = Some(edge.edge_id);
                }
                tx.execute(
                    "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'feedback', '', ?2)",
                    params![now_rfc3339(), format!("belief {action} on {fact_id} in {project} by {actor}: {reason}")],
                )?;
                Ok::<_, StoreError>((receipt, edge_id, effects, edge_changed))
            })();
            match receipt {
                Ok((receipt, edge_id, effects, edge_changed)) => {
                    tx.commit()?;
                    // Exact replays — a no-op fact write with no new edge —
                    // change no read-visible state: the mutation generation
                    // only advances when retrieval-affecting content moved.
                    if effects.retrieval_changed || edge_changed {
                        store.note_content_mutation();
                    }
                    Ok(FeedbackReceipt {
                        status: receipt.status,
                        kind: "belief".to_string(),
                        bias: None,
                        fact_id: Some(receipt.fact_id),
                        edge_id,
                    })
                }
                Err(e) => Err(e),
            }
        }
        "retract" => {
            let tx = store.conn.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO fact_retractions (fact_id, project, retracted_at, actor, reason)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![fact_id, project, now_rfc3339(), actor, reason],
            )?;
            tx.execute(
                "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'feedback', '', ?2)",
                params![now_rfc3339(), format!("belief retract on {fact_id} in {project} by {actor}: {reason}")],
            )?;
            tx.commit()?;
            store.note_content_mutation();
            Ok(FeedbackReceipt {
                status: "retracted".to_string(),
                kind: "belief".to_string(),
                bias: None,
                fact_id: Some(fact_id.to_string()),
                edge_id: None,
            })
        }
        other => Err(invalid_fact(format!("invalid belief action {other:?}: expected confirm|dispute|correct|retract"))),
    }
}

/// Load all active retraction rows: fact ids currently withdrawn by owner
/// retraction. Read-time application collapses these rows like any other
/// truth-maintenance override.
pub(crate) fn load_retractions(store: &Store) -> Result<std::collections::HashSet<String>, StoreError> {
    let mut stmt = store.conn.prepare("SELECT fact_id FROM fact_retractions")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<Result<std::collections::HashSet<_>, _>>()?)
}

/// Deterministic edge id exposed for feedback receipts referencing lineage.
#[allow(dead_code)]
pub(crate) fn correction_edge_id(project: &str, from: &str, to: &str) -> String {
    edge_id_for(project, from, to, "corrects")
}
