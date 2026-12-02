use rusqlite::params;
use super::*;


/// Whether a revision carries tier-2 metadata (checkpoint or lesson).
pub fn is_tier2(store: &Store, revision: &str) -> bool {
    store
        .conn
        .query_row("SELECT 1 FROM tier2_meta WHERE revision = ?1", params![revision], |_| Ok(()))
        .is_ok()
}


/// The tier-2 metadata row for one revision, when present.
/// (record_kind, category, use_when, check_locally, verification_status, payload_json)
pub fn tier2_meta_row(store: &Store, revision: &str) -> Option<(String, String, String, String, String, String)> {
    store
        .conn
        .query_row(
            "SELECT record_kind, category, use_when, check_locally, verification_status, payload_json FROM tier2_meta WHERE revision = ?1",
            params![revision],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        )
        .ok()
}


/// Distinct non-empty applicability scopes present in the corpus. Used for
/// corpus-derived query-scope recognition: any scope the owner actually uses
/// is recognized, rather than a hard-coded environment list.
pub fn distinct_scopes(store: &Store) -> Vec<String> {
    store
        .conn
        .prepare("SELECT DISTINCT scope FROM revisions WHERE scope != ''")
        .and_then(|mut stmt| {
            stmt.query_map(params![], |row| row.get::<_, String>(0))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
        })
        .unwrap_or_default()
}


/// Revoke one revision's visibility for one project. Persisted in SQLite, so
/// it survives restarts and is re-checked on every read and citation open.
pub fn revoke(store: &Store, revision: &str, project: &str) -> Result<(), StoreError> {
    revoke_with_actor(store, revision, project, "")
}


/// Selective revocation with an audit detail suffix — the REST owner API
/// records the non-secret actor label and reason here. Revocation rows and
/// their audit event commit atomically.
pub fn revoke_with_actor(store: &Store, revision: &str, project: &str, actor_detail: &str) -> Result<(), StoreError> {
    let tx = store.conn.unchecked_transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO revocations (revision, project) VALUES (?1, ?2)",
        params![revision, project],
    )?;
    let detail = if actor_detail.is_empty() {
        format!("project {project}")
    } else {
        format!("project {project} — {actor_detail}")
    };
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'revoke', ?2, ?3)",
        params![crate::types::now_iso(), revision, detail],
    )?;
    tx.commit()?;
    Ok(())
}


/// The revision visibility scope label used by citations. Passages inherit
/// the project of their revision.
pub fn revision_project(store: &Store, revision: &str) -> String {
    store
        .conn
        .query_row(
            "SELECT project FROM revisions WHERE revision = ?1",
            params![revision],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| "public".to_string())
}


// ---------------------------------------------------------------------------
// M2 phase 2 — owner inspection, correction, withdrawal and source deletion
// ---------------------------------------------------------------------------

/// One revision row as presented to the owner API, with computed lifecycle status.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OwnerRevisionRow {
    pub revision: String,
    pub article_id: String,
    pub title: String,
    pub author: String,
    pub source_type: String,
    pub project: String,
    pub scope: String,
    pub authority: i64,
    pub occurred_at: String,
    pub effective_from: String,
    pub effective_until: String,
    pub ingested_at: String,
    pub audience: String,
    pub supersedes: String,
    pub superseded_by: String,
    pub status: String,
    pub passages: usize,
    pub claim_key: String,
}


/// Compute the current successor of a revision chain: the revision that
/// transitively supersedes `revision`, or empty when `revision` is current.
pub fn current_successor(store: &Store, revision: &str) -> String {
    // Linear fast path: exactly one reachable head means no branching. When
    // branches exist this returns EMPTY rather than an arbitrary branch —
    // callers must use chain_heads and require the owner to choose. The prior
    // single-row query hid whichever branch SQLite didn't happen to return
    // first, in exactly the cases where conflict resolution matters most.
    let heads = chain_heads(store, revision);
    if heads.len() == 1 {
        heads.into_iter().next().unwrap_or_default()
    } else {
        String::new()
    }
}


/// All terminal chain heads reachable from `revision`, cycle-protected.
/// Traversal uses the SAME live-plus-tombstone linkage model as
/// chain_ancestors: a purged intermediate must not make the chain look
/// terminal — after r1 <- r2 <- r3 with r2 deleted, live-only traversal would
/// find r1 headless and let the owner correct it as if current, branching
/// against the lineage live head r3 already continues. Terminal nodes are
/// nevertheless correction targets, so only LIVE terminal heads are returned;
/// tombstone-dead-ended lineages yield no head at all. Empty when the
/// revision itself is terminal (or unknown).
pub fn chain_heads(store: &Store, revision: &str) -> std::collections::BTreeSet<String> {
    // Backward links (child -> supersedes target) from live rows UNION
    // deletion tombstones, inverted into forward adjacency (parent -> children).
    let links = supersession_links(store);
    let mut forward: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for (child, parent) in &links {
        forward.entry(parent.clone()).or_default().push(child.clone());
    }
    let mut terminals: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stack = vec![revision.to_string()];
    while let Some(cur) = stack.pop() {
        if !seen.insert(cur.clone()) {
            continue;
        }
        match forward.get(&cur) {
            Some(succs) if !succs.is_empty() => {
                for s in succs {
                    stack.push(s.clone());
                }
            }
            _ => {
                if cur != revision {
                    terminals.insert(cur);
                }
            }
        }
    }
    // Only live revisions are correction targets — a tombstoned terminal is
    // a deliberately destroyed dead end, not a head the owner can build on.
    terminals
        .into_iter()
        .filter(|t| {
            store
                .conn
                .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![t], |_| Ok(()))
                .is_ok()
        })
        .collect()
}


/// Lifecycle status of one revision for the owner view.
pub fn revision_status(store: &Store, revision: &str) -> String {
    let gone: bool = store
        .conn
        .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![revision], |_| Ok(()))
        .is_err();
    if gone {
        return "deleted".to_string();
    }
    let revoked_count: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM revocations WHERE revision = ?1",
            params![revision],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let withdrawn: bool = store
        .conn
        .query_row(
            "SELECT 1 FROM audit_events WHERE revision = ?1 AND event = 'withdraw'",
            params![revision],
            |_| Ok(()),
        )
        .is_ok();
    if withdrawn {
        return "withdrawn".to_string();
    }
    // Superseded means something supersedes THIS revision — direct-successor
    // existence, not a terminal-head lookup: with branching histories the
    // terminal-head set can be ambiguous (several heads) while the revision
    // is unambiguously superseded by each of its branches.
    let has_successor: bool = store
        .conn
        .query_row(
            "SELECT 1 FROM revisions WHERE supersedes = ?1 LIMIT 1",
            params![revision],
            |_| Ok(()),
        )
        .is_ok();
    if has_successor {
        return "superseded".to_string();
    }
    if revoked_count > 0 {
        return "revoked".to_string();
    }
    "current".to_string()
}


/// List revisions visible to the given projects, with optional filters.
pub fn list_revisions(
    store: &Store,
    projects: &[String],
    project: &str,
    scope: &str,
    status: &str,
    source_type: &str,
) -> Vec<OwnerRevisionRow> {
    let metas = all_revision_meta(store);
    let mut out = Vec::new();
    for m in metas {
        if !visible_to(store, &m, projects) {
            continue;
        }
        if !project.is_empty() && m.project != project {
            continue;
        }
        if !scope.is_empty() && m.scope != scope {
            continue;
        }
        if !source_type.is_empty() && m.source_type != source_type {
            continue;
        }
        let st = revision_status(store, &m.revision);
        if !status.is_empty() && st != status {
            continue;
        }
        let title: String = store
            .conn
            .query_row(
                "SELECT title FROM sources WHERE article_id = ?1",
                params![m.article_id],
                |row| row.get(0),
            )
            .unwrap_or_default();
        let passages: usize = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM passages WHERE revision = ?1",
                params![m.revision],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize;
        out.push(OwnerRevisionRow {
            revision: m.revision.clone(),
            article_id: m.article_id.clone(),
            title,
            author: m.author.clone(),
            source_type: m.source_type.clone(),
            project: m.project.clone(),
            scope: m.scope.clone(),
            authority: m.authority,
            occurred_at: m.occurred_at.clone().unwrap_or_default(),
            effective_from: m.effective_from.clone().unwrap_or_default(),
            effective_until: m.effective_until.clone().unwrap_or_default(),
            ingested_at: String::new(),
            audience: m.audience.clone(),
            supersedes: m.supersedes.clone().unwrap_or_default(),
            claim_key: m.claim_key.clone(),
            superseded_by: {
                // Linear chains display their single terminal head exactly as
                // before; branched histories must not hide a branch, so every
                // terminal head is shown.
                chain_heads(store, &m.revision).into_iter().collect::<Vec<_>>().join(",")
            },
            status: st,
            passages,
        });
    }
    out.sort_by(|a, b| a.revision.cmp(&b.revision));
    out
}


/// Audit timeline for one revision (and passages derived from it), newest last.
pub fn revision_timeline(store: &Store, revision: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = store
        .conn
        .prepare("SELECT ts, event, detail FROM audit_events WHERE revision = ?1 ORDER BY id")
    {
        if let Ok(rows) = stmt.query_map(params![revision], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        }) {
            for r in rows.flatten() {
                out.push(r);
            }
        }
    }
    out
}


/// Verbatim passage texts of one revision (owner inspection).
pub fn revision_passages(store: &Store, revision: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = store
        .conn
        .prepare("SELECT id, section, text FROM passages WHERE revision = ?1 ORDER BY id")
    {
        if let Ok(rows) = stmt.query_map(params![revision], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        }) {
            for r in rows.flatten() {
                out.push(r);
            }
        }
    }
    out
}


/// Withdraw a revision everywhere: revocation rows for every project plus the
/// public sphere, audit-recorded as a distinct owner withdrawal. Reads (current
/// and as-of) stop surfacing it immediately — and because revocation is
/// absolute, the withdrawn revision is hidden from reads, citations, and the
/// owner detail/timeline APIs alike. Retention deletion via ownership remains
/// available as the compliance escape hatch.
pub fn withdraw_revision(store: &Store, revision: &str, actor_detail: &str) -> Result<(), StoreError> {
    let mut projects: Vec<String> = vec!["public".to_string()];
    if let Ok(mut stmt) = store.conn.prepare("SELECT DISTINCT project FROM revisions") {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
            for p in rows.flatten() {
                if !projects.contains(&p) {
                    projects.push(p);
                }
            }
        }
    }
    let aud: String = store
        .conn
        .query_row(
            "SELECT audience FROM revisions WHERE revision = ?1",
            params![revision],
            |row| row.get(0),
        )
        .unwrap_or_default();
    for a in aud.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !projects.iter().any(|p| p == a) {
            projects.push(a.to_string());
        }
    }
    let tx = store.conn.unchecked_transaction()?;
    for p in &projects {
        tx.execute(
            "INSERT OR IGNORE INTO revocations (revision, project) VALUES (?1, ?2)",
            params![revision, p],
        )?;
    }
    // The roadmap's timeline requires WHO and WHY, not only what: the audit
    // detail carries the non-secret installation actor and the owner's
    // reason exactly as corrections and selective revocations do.
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'withdraw', ?2, ?3)",
        params![
            crate::types::now_iso(),
            revision,
            format!("{actor_detail} — withdrawal across {} projects", projects.len())
        ],
    )?;
    tx.commit()?;
    Ok(())
}


/// Whether a revision row exists (owner correction ordinal allocation).
pub fn revision_exists(store: &Store, revision: &str) -> bool {
    store
        .conn
        .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![revision], |_| Ok(()))
        .is_ok()
}


/// Append one audit event (owner API corrections/annotations).
pub fn insert_audit(store: &Store, event: &str, revision: &str, detail: &str) {
    store
        .conn
        .execute(
            "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, ?2, ?3, ?4)",
            params![crate::types::now_iso(), event, revision, detail],
        )
        .ok();
}

impl Store {
    pub fn passage_count(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0))?)
    }
}
