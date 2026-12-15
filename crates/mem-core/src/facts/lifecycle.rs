//! Deterministic anti-bloat lifecycle for durable facts. Archiving never
//! deletes facts or Tier-1 evidence; it only removes stale active rows from
//! default hot reads while preserving explicit historical access.

use super::*;
use crate::store::{Store, StoreError};
use rusqlite::params;


#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct FactStorageStats {
    pub facts_total: i64,
    pub hot_active: i64,
    pub entities_total: i64,
    pub supports_total: i64,
    pub facts_with_zero_supports: i64,
    /// Byte-span supports are schema-incapable of retaining quote text; this
    /// field is the explicit zero-residue audit signal consumed by gates.
    pub quote_text_residue: i64,
}

/// Deterministic storage accounting for lifecycle gates and operators. This
/// reads canonical rows only; it is observability, never retrieval logic.
pub fn fact_storage_stats(store: &Store) -> Result<FactStorageStats, StoreError> {
    let one = |sql: &str| -> Result<i64, StoreError> {
        Ok(store.conn.query_row(sql, [], |r| r.get(0))?)
    };
    // Evidence-quote residue scan across every durable truth-maintenance
    // table. `object_text` is the claim VALUE (the structured fact payload),
    // not copied evidence, so it is explicitly allowed; anything shaped like
    // a passage/span/quote text copy in these tables violates the zero-quote
    // invariant.
    let mut quote_residue = 0i64;
    for table in ["facts", "fact_assertions", "fact_supports", "fact_support_groups", "fact_edges"] {
        let mut pragma = store.conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols = pragma.query_map([], |r| r.get::<_, String>(1))?;
        for col in cols {
            let col = col?;
            let residue = col.contains("quote")
                || col == "text"
                || col == "span_text"
                || col == "passage_text"
                || col == "source_text"
                || col == "evidence_text"
                || (col.ends_with("_text") && col != "object_text");
            if residue {
                quote_residue += 1;
            }
        }
    }
    Ok(FactStorageStats {
        facts_total: one("SELECT COUNT(*) FROM facts")?,
        hot_active: one("SELECT COUNT(*) FROM facts WHERE staleness_tier = 'hot' AND status = 'active'")?,
        entities_total: one("SELECT COUNT(*) FROM entities")?,
        supports_total: one("SELECT COUNT(*) FROM fact_supports")?,
        facts_with_zero_supports: one(
            "SELECT COUNT(*) FROM facts f WHERE NOT EXISTS (SELECT 1 FROM fact_supports fs WHERE fs.fact_id = f.fact_id)",
        )?,
        quote_text_residue: quote_residue,
    })
}

/// Archive hot active facts whose last confirmation is strictly older than
/// the policy horizon. Superseded/conflicted history already carries its own
/// lifecycle state and is not rewritten here.
pub fn archive_stale_facts(store: &Store, policy: &StalenessPolicy) -> Result<ArchiveReport, StoreError> {
    archive_stale_facts_in_projects(store, policy, &[])
}

/// Project-scoped variant used by the authenticated service boundary. An
/// empty project list means all projects (core callers only); the server
/// always constrains owner invocations to owned projects.
pub fn archive_stale_facts_in_projects(
    store: &Store,
    policy: &StalenessPolicy,
    projects: &[String],
) -> Result<ArchiveReport, StoreError> {
    if !crate::types::valid_calendar_date(&policy.as_of) {
        return Err(invalid_fact(format!("as_of must be YYYY-MM-DD, got {:?}", policy.as_of)));
    }
    let as_of_epoch = unix_seconds_from_iso(&policy.as_of)
        .ok_or_else(|| invalid_fact("as_of could not be converted to Unix seconds"))?;
    let threshold = policy.stale_after_days as i64 * 86_400;
    let mut rows = Vec::new();
    if projects.is_empty() {
        let sql = format!("SELECT {FACT_COLUMNS} FROM facts WHERE status = 'active' AND staleness_tier = 'hot'");
        let mut stmt = store.conn.prepare(&sql)?;
        let mapped = stmt.query_map([], fact_from_row)?;
        for row in mapped {
            rows.push(row?);
        }
    } else {
        let marks = projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT {FACT_COLUMNS} FROM facts WHERE status = 'active' AND staleness_tier = 'hot' AND project IN ({marks})"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let mapped = stmt.query_map(rusqlite::params_from_iter(projects.iter()), fact_from_row)?;
        for row in mapped {
            rows.push(row?);
        }
    }
    let scanned = rows.len();
    let mut archived = 0usize;
    let tx = store.conn.unchecked_transaction()?;
    for row in rows {
        let Some(last) = unix_seconds_from_iso(&row.last_confirmed_at) else { continue };
        if as_of_epoch - last > threshold {
            tx.execute(
                "UPDATE facts SET staleness_tier = 'archived' WHERE fact_id = ?1",
                params![row.fact_id],
            )?;
            archived += 1;
        }
    }
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'fact-archive-stale', 'fact:archive-stale', ?2)",
        params![
            crate::types::now_iso(),
            format!("{} archived of {} scanned hot active facts; stale_after_days={} as_of={}", archived, scanned, policy.stale_after_days, policy.as_of),
        ],
    )?;
    tx.commit()?;
    // A zero-archive scan changes no durable fact state — the audit row is
    // not read-path-visible — so the mutation generation stays put.
    if archived > 0 {
        store.note_content_mutation();
    }
    Ok(ArchiveReport {
        status: "ok".to_string(),
        as_of: policy.as_of.clone(),
        stale_after_days: policy.stale_after_days,
        scanned,
        archived,
    })
}
