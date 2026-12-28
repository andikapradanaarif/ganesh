use rusqlite::params;
use super::*;


/// Whether a revision carries tier-2 metadata (checkpoint or lesson).
pub fn is_tier2(store: &Store, revision: &str) -> Result<bool, StoreError> {
    match store
        .conn
        .query_row("SELECT 1 FROM tier2_meta WHERE revision = ?1", params![revision], |_| Ok(()))
    {
        Ok(()) => Ok(true),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
        Err(e) => Err(e.into()),
    }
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
    store.note_content_mutation();
    Ok(())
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



/// All terminal chain heads reachable from `revision`, cycle-protected.
/// Traversal uses the SAME live-plus-tombstone linkage model as
/// chain_ancestors: a purged intermediate must not make the chain look
/// terminal — after r1 <- r2 <- r3 with r2 deleted, live-only traversal would
/// find r1 headless and let the owner correct it as if current, branching
/// against the lineage live head r3 already continues. Terminal nodes are
/// nevertheless correction targets, so only LIVE terminal heads are returned;
/// tombstone-dead-ended lineages yield no head at all. Empty when the
/// revision itself is terminal (or unknown).
pub fn chain_heads(store: &Store, revision: &str) -> Result<std::collections::BTreeSet<String>, StoreError> {
    // Backward links (child -> supersedes target) from live rows UNION
    // deletion tombstones, inverted into forward adjacency (parent -> children).
    let links = supersession_links(store)?;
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
    Ok(terminals
        .into_iter()
        .filter(|t| {
            store
                .conn
                .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![t], |_| Ok(()))
                .is_ok()
        })
        .collect())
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
) -> Result<Vec<OwnerRevisionRow>, StoreError> {
    let metas = all_revision_meta(store)?;
    let mut out = Vec::new();
    for m in metas {
        if !visible_to(store, &m, projects)? {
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
                chain_heads(store, &m.revision)?.into_iter().collect::<Vec<_>>().join(",")
            },
            status: st,
            passages,
        });
    }
    out.sort_by(|a, b| a.revision.cmp(&b.revision));
    Ok(out)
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
    // Withdrawal covers every normalized audience grant as well as every
    // owning project. The legacy CSV column is not an authorization source.
    let mut stmt = store.conn.prepare("SELECT project FROM revision_audiences WHERE revision = ?1")?;
    let rows = stmt.query_map(params![revision], |row| row.get::<_, String>(0))?;
    for a in rows {
        let a = a?;
        if !projects.iter().any(|p| p == &a) {
            projects.push(a);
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
    store.note_content_mutation();
    Ok(())
}


/// Whether a revision row exists (owner correction ordinal allocation).
pub fn revision_exists(store: &Store, revision: &str) -> bool {
    store
        .conn
        .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![revision], |_| Ok(()))
        .is_ok()
}


impl Store {
    pub fn passage_count(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0))?)
    }

    pub fn fact_count(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))?)
    }
}

/// occurred_at of one revision — corrections read lifecycle metadata from
/// the chain head.
pub fn revision_occurred_at(store: &Store, revision: &str) -> Option<String> {
    store
        .conn
        .query_row(
            "SELECT occurred_at FROM revisions WHERE revision = ?1",
            params![revision],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
}

/// Support links of one claim revision — corrections inherit these by
/// default so the evidence contract survives curation.
pub fn supports_for(store: &Store, claim_revision: &str) -> Vec<String> {
    let mut stmt = match store.conn.prepare("SELECT support_revision FROM supports WHERE claim_revision = ?1") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    stmt.query_map(params![claim_revision], |r| r.get::<_, String>(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

/// All usage events in insertion order — the value view's single scan.
pub fn usage_event_rows(store: &Store) -> Vec<(String, String, String, String, String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = store.conn.prepare(
        "SELECT ts, event_type, revision, project, actor, detail FROM usage_events ORDER BY id"
    ) {
        if let Ok(rows) = stmt.query_map(params![], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?))
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

/// FTS index row count — divergence from passage_count means a stale index.
/// Returns -1 when the FTS table does not exist.
pub fn fts_passage_count(store: &Store) -> i64 {
    store
        .conn
        .query_row("SELECT COUNT(*) FROM passages_fts", [], |r| r.get(0))
        .unwrap_or(-1)
}

/// kv_meta lookup — embedding watermarks and small persistent metadata.
pub fn kv_meta_get(store: &Store, key: &str) -> Option<String> {
    store
        .conn
        .query_row("SELECT value FROM kv_meta WHERE key = ?1", params![key], |r| r.get::<_, String>(0))
        .ok()
}

/// Embedding integrity counts: passages missing any embedding row, and rows
/// whose blob width is not exactly dim*4 bytes. Correct watermarks over
/// partial embeddings is exactly what a crash mid-batch leaves behind.
pub fn embedding_integrity_counts(store: &Store, active_dim: usize) -> (i64, i64) {
    let missing: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM passages p LEFT JOIN embeddings e ON e.passage_id = p.id WHERE e.passage_id IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let malformed: i64 = if active_dim > 0 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM embeddings WHERE length(vector) != ?1",
                params![(active_dim * 4) as i64],
                |r| r.get(0),
            )
            .unwrap_or(0)
    } else {
        0
    };
    (missing, malformed)
}

/// Whether durable fact embeddings need a derived-index rebuild for the
/// active embedder. A nonempty fact table is valid only when the semantic-text
/// watermark matches the active vector space AND every row has a complete,
/// correctly sized vector; passage-level watermarks say nothing about this
/// independent durable table.
pub fn fact_embeddings_need_rebuild(store: &Store, active_dim: usize, active_model: &str) -> bool {
    let facts: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
        .unwrap_or(0);
    if facts == 0 || active_dim == 0 {
        return false;
    }
    let expected = format!("fact-semantic-v3|{active_model}");
    if kv_meta_get(store, "fact_embed_text").as_deref() != Some(expected.as_str()) {
        return true;
    }
    let bad: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM facts WHERE embedding IS NULL OR length(embedding) != ?1",
            params![(active_dim * 4) as i64],
            |r| r.get(0),
        )
        .unwrap_or(1);
    bad > 0
}

/// Token-boundary exact replacement: only occurrences delimited by
/// non-token characters count, so key-alpha does not rewrite inside
/// key-alphabet or xkey-alpha.
pub fn redact_token(text: &str, key: &str, label: &str) -> String {
    fn token_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '-' || c == '_'
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(key) {
        let before_ok = rest[..pos].chars().last().is_none_or(|c| !token_char(c));
        let after = &rest[pos + key.len()..];
        let after_ok = after.chars().next().is_none_or(|c| !token_char(c));
        if before_ok && after_ok {
            out.push_str(&rest[..pos]);
            out.push_str(label);
        } else {
            out.push_str(&rest[..pos + key.len()]);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// One-shot startup credential remediation: redact exact configured keys
/// from revisions.author and audit detail prose. Returns rows redacted.
pub fn redact_leaked_keys(store: &Store, key_labels: &[(String, String)]) -> Result<usize, StoreError> {
    let mut redacted = 0usize;
    for (key, label) in key_labels {
        // Embedding rows embed the author in their input context (PR #229
        // review): redacting canonical rows without regenerating these
        // vectors leaves key-derived derived state — and rebuild only fills
        // MISSING rows, so the stale vectors must be deleted to force
        // regeneration. Model-less deployments skip deletion: the vectors
        // could never be regenerated and would be lost outright.
        if crate::embed::available() {
            let mut stmt = store.conn.prepare("SELECT revision FROM revisions WHERE author = ?1")?;
            let revs: Vec<String> = stmt
                .query_map(params![key], |r| r.get(0))?
                .flatten()
                .collect();
            for rev in &revs {
                store.conn.execute(
                    "DELETE FROM embeddings WHERE passage_id IN (SELECT id FROM passages WHERE revision = ?1)",
                    params![rev],
                )?;
                store.conn.execute(
                    "DELETE FROM embedding_migration_passages WHERE passage_id IN (SELECT id FROM passages WHERE revision = ?1)",
                    params![rev],
                )?;
            }
        }
        redacted += store
            .conn
            .execute("UPDATE revisions SET author = ?1 WHERE author = ?2", params![label, key])
            .unwrap_or(0);
        // The audit scan MUST fail loudly: this migration exists to clean
        // credential-bearing rows out of exactly the malformed legacy
        // databases that would error here — a swallowed failure boots the
        // server with raw bearer keys still sitting in audit_events.detail.
        // (The UPDATE row counts keep the original best-effort unwrap_or(0)
        // semantics; individual row-decode errors are flattened away exactly
        // as in the pre-refactor startup code.)
        let rows: Vec<(i64, String)> = {
            let mut stmt = store.conn.prepare("SELECT rowid, detail FROM audit_events WHERE instr(detail, ?1) > 0")?;
            let mapped = stmt.query_map(params![key], |r| Ok((r.get(0)?, r.get(1)?)))?;
            mapped.flatten().collect()
        };
        for (rowid, detail) in rows {
            let redacted_detail = redact_token(&detail, key, label);
            if redacted_detail != detail {
                redacted += store
                    .conn
                    .execute("UPDATE audit_events SET detail = ?1 WHERE rowid = ?2", params![redacted_detail, rowid])
                    .unwrap_or(0);
            }
        }
    }
    if redacted > 0 {
        store.note_content_mutation();
    }
    Ok(redacted)
}

/// Total embedding rows — integrity verification.
pub fn embedding_row_count(store: &Store) -> i64 {
    store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap_or(0)
}

/// Embedding rows whose blob width differs from the expected byte width.
pub fn malformed_embedding_count(store: &Store, width_bytes: i64) -> i64 {
    store
        .conn
        .query_row("SELECT COUNT(*) FROM embeddings WHERE length(vector) != ?1", params![width_bytes], |r| r.get(0))
        .unwrap_or(0)
}

/// Author column of one revision.
pub fn revision_author(store: &Store, revision: &str) -> Option<String> {
    store
        .conn
        .query_row("SELECT author FROM revisions WHERE revision = ?1", params![revision], |r| r.get(0))
        .ok()
}

/// (revision, author) rows for every revision — credential-hygiene audit.
pub fn revision_author_rows(store: &Store) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = store.conn.prepare("SELECT revision, author FROM revisions") {
        if let Ok(rows) = stmt.query_map(params![], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            out.extend(rows.flatten());
        }
    }
    out
}

/// Audit detail for one (revision, event) pair, most recent first.
pub fn audit_detail_for(store: &Store, revision: &str, event: &str) -> Option<String> {
    store
        .conn
        .query_row(
            "SELECT detail FROM audit_events WHERE revision = ?1 AND event = ?2",
            params![revision, event],
            |r| r.get(0),
        )
        .ok()
}

/// Audit detail by rowid.
pub fn audit_detail_by_rowid(store: &Store, rowid: i64) -> Option<String> {
    store
        .conn
        .query_row("SELECT detail FROM audit_events WHERE rowid = ?1", params![rowid], |r| r.get(0))
        .ok()
}

/// All (event, detail) audit rows.
pub fn audit_event_rows(store: &Store) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = store.conn.prepare("SELECT event, detail FROM audit_events") {
        if let Ok(rows) = stmt.query_map(params![], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            out.extend(rows.flatten());
        }
    }
    out
}

/// Raw scope column of one revision.
pub fn revision_scope_raw(store: &Store, revision: &str) -> Option<String> {
    store
        .conn
        .query_row("SELECT scope FROM revisions WHERE revision = ?1", params![revision], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
}

/// Raw supersedes column of one revision.
pub fn revision_supersedes_raw(store: &Store, revision: &str) -> Option<String> {
    store
        .conn
        .query_row("SELECT supersedes FROM revisions WHERE revision = ?1", params![revision], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
}

/// First passage id of a revision in sequence order — citation token base.
pub fn first_passage_id(store: &Store, revision: &str) -> Option<String> {
    store
        .conn
        .query_row(
            "SELECT id FROM passages WHERE revision = ?1 ORDER BY seq ASC LIMIT 1",
            params![revision],
            |row| row.get(0),
        )
        .ok()
}

/// Audit event counts: total and per-event-type, for harness verification.
pub fn audit_counts(store: &Store) -> (i64, i64) {
    let total: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM audit_events", [], |r| r.get(0))
        .unwrap_or(0);
    let revoked: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM audit_events WHERE event = 'revoke'", [], |r| r.get(0))
        .unwrap_or(0);
    (total, revoked)
}

/// Citation token bound to any passage of a revision — import creates them
/// per passage; tests and harnesses resolve through this rather than SQL.
pub fn citation_token_for_revision(store: &Store, revision: &str) -> Option<String> {
    store
        .conn
        .query_row(
            "SELECT c.token FROM citations c JOIN passages p ON c.passage_id = p.id WHERE p.revision = ?1 LIMIT 1",
            params![revision],
            |r| r.get(0),
        )
        .ok()
}
