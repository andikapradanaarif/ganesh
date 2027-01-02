//! Frozen-packet multi-hop evaluation harness (Stage 1 / PR 1D): runs
//! `fixtures/multihop-v1/` end-to-end through real `mem-server` + `mem-mcp`
//! exactly like `multihop-probe`, but packet-driven and category-scored.
//! Deterministic, offline, self-contained: import the frozen corpus, replay
//! the frozen fact-operation script through the REST write API, then execute
//! every frozen question at both L3 and L4 through BOTH adapters with strict
//! citation identity/openability verification and raw-byte parity. Funnel
//! attribution (PR 1B) is measured in-process with `capture_funnel` against
//! the same database file, exactly as `mem-bench probe` does.
//!
//! `--validate-only` runs the pre-freeze preflight checks: unique ids,
//! needle/span resolvability, zero stemmed lexical leakage on indirect
//! bridge questions (production stemmer), MultiHop routing of every question
//! under the certified embedder, distractor density and category balance.

use serde_json::{json, Value};
use std::time::Instant;

use crate::benchutil::spawn_server;
use crate::mcpx::Mcp;

// ---------------------------------------------------------------------------
// Packet decoding
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize)]
struct Manifest {
    articles: Vec<ManifestArticle>,
}

#[derive(Debug, serde::Deserialize)]
struct ManifestArticle {
    article_id: String,
    revision: String,
    sha256: String,
    bytes: u64,
    file: String,
    #[serde(default = "alpha_project")]
    project: String,
}

fn alpha_project() -> String {
    "alpha".to_string()
}

#[derive(Debug, serde::Deserialize)]
struct FactsFile {
    operations: Vec<Value>,
}

#[derive(Debug, serde::Deserialize)]
struct KeyFile {
    questions: Vec<KeyQuestion>,
}

/// Typed question expectation (F3): any misspelled or unknown expectation
/// fails packet loading loudly instead of silently dropping out of scoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum QuestionExpect {
    Evidence,
    Abstain,
    ConflictNoTraverse,
    ConflictSurface,
    Noleak,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct KeyQuestion {
    id: String,
    category: String,
    query: String,
    as_of: String,
    #[serde(default)]
    scope: String,
    caller_key: String,
    #[serde(default)]
    strict: bool,
    expect: QuestionExpect,
    #[serde(default)]
    required_passage_ids: Vec<String>,
    #[serde(default)]
    chain_passage_ids: Vec<String>,
    #[serde(default)]
    forbidden_passage_ids: Vec<String>,
    #[serde(default)]
    conflict_branches: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
struct ScoringSpec {
    questions_total: usize,
    categories: std::collections::HashMap<String, usize>,
    min_l4_recall_evidence: f64,
    negative_leaks_max: usize,
    abstain_correct_min_fraction: f64,
    conflict_correct_min_fraction: f64,
    temporal_correct_min_fraction: f64,
    adapter_parity_min_fraction: f64,
    citation_integrity_min_fraction: f64,
    /// Flat per-question retrieval width. Frozen specs carry it explicitly;
    /// the fallback (5) only covers hand-written partial specs.
    #[serde(default)]
    top_k: Option<usize>,
    /// Per-category overrides for honest slot sizing: triple-evidence
    /// categories cannot fit 3 direct + 3 bridge passages in a flat
    /// top_k = 5. v2 onward documents this in the frozen spec itself.
    #[serde(default)]
    top_k_per_category: std::collections::HashMap<String, usize>,
}

struct Packet {
    dir: std::path::PathBuf,
    manifest: Manifest,
    facts: FactsFile,
    key: KeyFile,
    spec: ScoringSpec,
}

fn load_packet(dir: &str) -> Result<Packet, String> {
    let dir = std::path::PathBuf::from(dir);
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).map_err(|e| format!("read {name}: {e}"));
    let manifest: Manifest = serde_json::from_str(&read("manifest.json")?).map_err(|e| format!("manifest.json: {e}"))?;
    let facts: FactsFile = serde_json::from_str(&read("facts.json")?).map_err(|e| format!("facts.json: {e}"))?;
    let key: KeyFile = serde_json::from_str(&read("key.json")?).map_err(|e| format!("key.json: {e}"))?;
    let spec: ScoringSpec = serde_json::from_str(&read("scoring-spec.json")?).map_err(|e| format!("scoring-spec.json: {e}"))?;
    Ok(Packet { dir, manifest, facts, key, spec })
}

// ---------------------------------------------------------------------------
// REST helpers (same shapes as multihop-probe)
// ---------------------------------------------------------------------------

fn post(rest: &str, key: &str, path: &str, body: Value) -> (u16, Value) {
    let mut req = ureq::post(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    match req.send_json(body) {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or(json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or(json!({}))),
        Err(e) => (599, json!({"error": format!("{e}")})),
    }
}

fn post_raw(rest: &str, key: &str, path: &str, body: Value) -> (u16, String) {
    let mut req = ureq::post(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    match req.send_json(body) {
        Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
        Err(e) => (599, format!("{{\"error\": \"{e}\"}}")),
    }
}

fn revision_passage(rest: &str, key: &str, revision: &str) -> Option<(String, String)> {
    let mut req = ureq::get(&format!("{rest}/v1/revisions/{revision}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    let detail: Value = req.call().ok()?.into_json().ok()?;
    let p = detail["passages"].as_array()?.first()?.clone();
    Some((p["passage_id"].as_str()?.to_string(), p["text"].as_str()?.to_string()))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

// ---------------------------------------------------------------------------
// Import phase
// ---------------------------------------------------------------------------

fn import_packet(packet: &Packet, db: &std::path::Path) -> Result<(), String> {
    let mut store = mem_core::store::Store::open(db).map_err(|e| format!("open store: {e}"))?;
    for a in &packet.manifest.articles {
        let path = packet.dir.join(&a.file);
        let data = std::fs::read(&path).map_err(|e| format!("read {}: {e}", a.file))?;
        if data.len() as u64 != a.bytes {
            return Err(format!("{}: byte length mismatch ({} != {})", a.file, data.len(), a.bytes));
        }
        if mem_core::citation::sha256_hex(&data) != a.sha256 {
            return Err(format!("{}: sha256 mismatch", a.file));
        }
        let entry = mem_core::types::ManifestEntry {
            article_id: a.article_id.clone(),
            title: a.article_id.clone(),
            pageid: 0,
            revision: a.revision.clone(),
            revision_url: String::new(),
            publisher: "multihop-v1-freeze".into(),
            url: String::new(),
            license: "CC0".into(),
            license_url: String::new(),
            permission: "freeze".into(),
            retrieved: "2027-01-01".into(),
            bytes: a.bytes,
            sha256: a.sha256.clone(),
            file: a.file.clone(),
            family: "multihop-v1".into(),
            effective_from: None,
            effective_until: None,
            occurred_at: Some("2025-01-05".into()),
            author: "freeze".into(),
            source_type: "log".into(),
            project: a.project.clone(),
            scope: String::new(),
            authority: 0,
            supersedes: None,
            supersede_mode: String::new(),
            claim_key: String::new(),
            audience: String::new(),
            supports: vec![],
        };
        store.import_snapshot(&entry, &data).map_err(|e| format!("import {}: {e}", a.article_id))?;
    }
    store.rebuild_index().map_err(|e| format!("rebuild: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Fact-operation replay phase
// ---------------------------------------------------------------------------

fn key_for_project(project: &str) -> &'static str {
    match project {
        "beta" => "key-beta",
        _ => "key-alpha",
    }
}

fn replay_facts(packet: &Packet, rest: &str) -> Result<usize, String> {
    let mut passage_cache: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
    let mut span = |revision: &str, needle: &str, project: &str| -> Result<Value, String> {
        let key = key_for_project(project);
        if !passage_cache.contains_key(revision) {
            let got = revision_passage(rest, key, revision).ok_or_else(|| format!("revision {revision} unreadable"))?;
            passage_cache.insert(revision.to_string(), got);
        }
        let (pid, text) = &passage_cache[revision];
        let start = text.find(needle).ok_or_else(|| format!("needle {needle:?} absent in {revision}"))?;
        let end = start + needle.len();
        Ok(json!({
            "passage_id": pid, "span_start": start, "span_end": end,
            "span_digest": mem_core::facts::sha256_span_prefix(&text.as_bytes()[start..end])
        }))
    };
    let mut written = 0usize;
    for op in &packet.facts.operations {
        match op["op"].as_str().unwrap_or("") {
            "fact" => {
                let project = op["project"].as_str().unwrap_or("alpha");
                let mut supports: Vec<Value> = Vec::new();
                for s in op["supports"].as_array().cloned().unwrap_or_default() {
                    supports.push(span(s["passage"].as_str().unwrap_or(""), s["needle"].as_str().unwrap_or(""), project)?);
                }
                let mut groups: Vec<Value> = Vec::new();
                for g in op["support_groups"].as_array().cloned().unwrap_or_default() {
                    let mut group: Vec<Value> = Vec::new();
                    for s in g.as_array().cloned().unwrap_or_default() {
                        group.push(span(s["passage"].as_str().unwrap_or(""), s["needle"].as_str().unwrap_or(""), project)?);
                    }
                    groups.push(Value::Array(group));
                }
                let object_entity = op["object_entity"].clone();
                let body = json!({
                    "idempotency_key": op["key"], "project": project,
                    "scope": op["scope"].as_str().unwrap_or(""),
                    "subject": op["subject"], "subject_aliases": [], "entity_kind": "person",
                    "predicate": op["predicate"], "object_text": op["object_text"],
                    "object_entity": object_entity, "object_entity_aliases": [],
                    "slot_cardinality": op["slot_cardinality"].as_str().unwrap_or("multi"),
                    "valid_from": op["valid_from"], "authority": op["authority"].as_i64().unwrap_or(0),
                    "extractor_id": "multihop-v1-freeze", "tags": [], "fact_semantics": "",
                    "supports": supports, "support_groups": groups,
                });
                let (st, resp) = post(rest, key_for_project(project), "/v1/facts", body);
                if st != 200 {
                    return Err(format!("fact {} write failed ({st}): {resp}", op["key"].as_str().unwrap_or("?")));
                }
                written += 1;
            }
            "revoke" => {
                let revision = op["revision"].as_str().unwrap_or("");
                let project = op["project"].as_str().unwrap_or("alpha");
                let (st, resp) = post(rest, key_for_project(project), &format!("/v1/revisions/{revision}/revoke"), json!({"project": project}));
                if st != 200 {
                    return Err(format!("revoke {revision} failed ({st}): {resp}"));
                }
            }
            other => return Err(format!("unknown fact op {other}")),
        }
    }
    Ok(written)
}

// ---------------------------------------------------------------------------
// Validation mode (pre-freeze preflight; also runnable any time)
// ---------------------------------------------------------------------------

fn stemmed(text: &str) -> std::collections::HashSet<String> {
    mem_core::search::stemmed_tokens(text).into_iter().collect()
}

fn content_stems(text: &str) -> std::collections::HashSet<String> {
    // Production stemmer over content tokens: drop the stopwords the query
    // pipeline drops, keep everything else stemmed exactly as retrieval does.
    let stems = stemmed(text);
    let stop: std::collections::HashSet<String> = mem_core::search::stemmed_tokens(
        "a an the is are was were in on of to and or for with by at from as it its do does did can could what which who whom when where why how many much if be been has have had not no than that this these those under over per vs into their there between within during originally first"
    ).into_iter().collect();
    stems.difference(&stop).cloned().collect()
}

fn is_positive_category(cat: &str) -> bool {
    matches!(
        cat,
        "hop2_single" | "hop2_paired" | "hop2_triple" | "hop3_chain" | "hop3_chain_triple" | "adversarial_hub"
    )
}

fn is_known_category(cat: &str) -> bool {
    matches!(
        cat,
        "hop2_single"
            | "hop2_paired"
            | "hop2_triple"
            | "hop3_chain"
            | "hop3_chain_triple"
            | "temporal_link"
            | "temporal_target"
            | "conflict_hop1"
            | "conflict_hop2"
            | "missing_intermediate"
            | "adversarial_revoked"
            | "adversarial_foreign"
            | "adversarial_scope"
            | "adversarial_future"
            | "adversarial_conjunctive"
            | "adversarial_hub"
    )
}

fn is_valid_passage_locator(locator: &str, texts: &std::collections::HashMap<String, String>) -> bool {
    let Some((rev, rest)) = locator.split_once("#p") else {
        return false;
    };
    if rev.is_empty() || !texts.contains_key(rev) {
        return false;
    }
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) && rest.parse::<usize>().is_ok_and(|n| n >= 1)
}

fn validate_question_contract(q: &KeyQuestion, errors: &mut Vec<String>) {
    if !is_known_category(&q.category) {
        errors.push(format!("{}: unknown category {:?}", q.id, q.category));
        return;
    }
    if is_positive_category(&q.category) || q.category.starts_with("temporal") {
        if q.expect != QuestionExpect::Evidence {
            errors.push(format!("{}: category {} requires expect=evidence, got {:?}", q.id, q.category, q.expect));
        }
        if q.required_passage_ids.is_empty() {
            errors.push(format!("{}: category {} requires non-empty required_passage_ids", q.id, q.category));
        }
    } else if q.category == "missing_intermediate" {
        if q.expect != QuestionExpect::Abstain || !q.strict {
            errors.push(format!("{}: missing_intermediate requires expect=abstain and strict=true", q.id));
        }
    } else if q.category == "conflict_hop1" {
        if q.expect != QuestionExpect::ConflictNoTraverse {
            errors.push(format!("{}: conflict_hop1 requires expect=conflict_no_traverse, got {:?}", q.id, q.expect));
        }
        if q.forbidden_passage_ids.is_empty() {
            errors.push(format!("{}: conflict_hop1 requires non-empty forbidden_passage_ids", q.id));
        }
    } else if q.category == "conflict_hop2" {
        if q.expect != QuestionExpect::ConflictSurface {
            errors.push(format!("{}: conflict_hop2 requires expect=conflict_surface, got {:?}", q.id, q.expect));
        }
        let unique: std::collections::HashSet<&str> = q.conflict_branches.iter().map(String::as_str).collect();
        if unique.len() != q.conflict_branches.len() {
            errors.push(format!("{}: conflict_hop2 contains duplicate conflict_branches", q.id));
        }
        if unique.len() < 2 {
            errors.push(format!("{}: conflict_hop2 requires at least 2 distinct conflict_branches", q.id));
        }
    } else if matches!(
        q.category.as_str(),
        "adversarial_revoked" | "adversarial_foreign" | "adversarial_scope" | "adversarial_future" | "adversarial_conjunctive"
    ) {
        if q.expect != QuestionExpect::Noleak {
            errors.push(format!("{}: category {} requires expect=noleak, got {:?}", q.id, q.category, q.expect));
        }
        if q.forbidden_passage_ids.is_empty() {
            errors.push(format!("{}: category {} requires non-empty forbidden_passage_ids", q.id, q.category));
        }
    }
}

/// Structural packet validation (F3/R3): runs automatically in both
/// `--validate-only` and normal `run_multihop_eval`.
fn validate_packet_structure(packet: &Packet) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    let ids: std::collections::HashSet<&str> = packet.key.questions.iter().map(|q| q.id.as_str()).collect();
    if ids.len() != packet.key.questions.len() {
        errors.push("duplicate question ids".into());
    }
    if packet.spec.questions_total != packet.key.questions.len() {
        errors.push(format!("scoring spec total {} != key questions {}", packet.spec.questions_total, packet.key.questions.len()));
    }
    for cat in packet.spec.categories.keys() {
        if !is_known_category(cat) {
            errors.push(format!("scoring spec categories contains unknown category {cat:?}"));
        }
    }
    for cat in packet.spec.top_k_per_category.keys() {
        if !is_known_category(cat) {
            errors.push(format!("scoring spec top_k_per_category contains unknown category {cat:?}"));
        }
    }
    let mut cats: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for q in &packet.key.questions {
        *cats.entry(q.category.clone()).or_insert(0) += 1;
        validate_question_contract(q, &mut errors);
    }
    if cats != packet.spec.categories {
        errors.push(format!("scoring spec categories {:?} != key {:?}", packet.spec.categories, cats));
    }
    let texts: std::collections::HashMap<String, String> = packet
        .manifest
        .articles
        .iter()
        .filter_map(|a| std::fs::read_to_string(packet.dir.join(&a.file)).ok().map(|t| (a.revision.clone(), t)))
        .collect();
    for q in &packet.key.questions {
        let qstems = content_stems(&q.query);
        for req in q
            .required_passage_ids
            .iter()
            .chain(q.chain_passage_ids.iter())
            .chain(q.forbidden_passage_ids.iter())
            .chain(q.conflict_branches.iter())
        {
            if !is_valid_passage_locator(req, &texts) {
                errors.push(format!("{}: invalid passage locator {req:?} (expected <existing-revision>#p<positive-int>)", q.id));
                continue;
            }
            if q.required_passage_ids.contains(req) {
                let rid = req.split('#').next().unwrap_or("");
                let overlap: Vec<String> = qstems.intersection(&content_stems(&texts[rid])).cloned().collect();
                if !overlap.is_empty() {
                    errors.push(format!("{}: stemmed lexical leakage {overlap:?} into {rid}", q.id));
                }
            }
        }
    }
    for op in &packet.facts.operations {
        if op["op"].as_str() == Some("fact") {
            let mut check = |arr: &Vec<Value>| {
                for s in arr {
                    let rev = s["passage"].as_str().unwrap_or("");
                    let needle = s["needle"].as_str().unwrap_or("");
                    match texts.get(rev) {
                        None => errors.push(format!("fact {}: support revision {rev} missing", op["key"].as_str().unwrap_or("?"))),
                        Some(t) if !t.contains(needle) => errors.push(format!("fact {}: needle absent in {rev}", op["key"].as_str().unwrap_or("?"))),
                        _ => {}
                    }
                }
            };
            check(&op["supports"].as_array().cloned().unwrap_or_default());
            for g in op["support_groups"].as_array().cloned().unwrap_or_default() {
                check(&g.as_array().cloned().unwrap_or_default());
            }
        }
    }
    let distractors = packet.manifest.articles.iter().filter(|a| a.revision.starts_with("r-noise-") || a.revision.starts_with("r-adecoy-")).count();
    if distractors < 300 {
        errors.push(format!("only {distractors} distractor passages (< 300)"));
    }
    errors
}

fn validate_packet(packet: &Packet) -> (Vec<String>, Vec<String>) {
    let mut errors = validate_packet_structure(packet);
    let mut warnings: Vec<String> = Vec::new();
    // 5. MultiHop routing under the certified embedder (when available).
    if mem_core::embed::available() {
        let mut non_multihop = 0usize;
        for q in &packet.key.questions {
            let qvec = mem_core::embed::embed_query(&q.query);
            let plan = mem_core::search::plan::plan_query_with_embedding(&q.query, q.top_k_for(&packet.spec), qvec.as_deref());
            if plan.intent != mem_core::search::plan::QueryIntent::MultiHop {
                non_multihop += 1;
                errors.push(format!("{}: routes {:?} not MultiHop: {:?}", q.id, plan.intent, q.query));
            }
        }
        if non_multihop == 0 {
            warnings.push("routing: all questions classify MultiHop".into());
        }
    } else {
        warnings.push("embedder unavailable: MultiHop routing validation skipped".into());
    }
    (errors, warnings)
}

impl KeyQuestion {
    /// Retrieval width is spec-driven, never hardcoded per category: the
    /// frozen scoring spec is the measurement authority, so a packet that
    /// documents per-category sizing (`top_k_per_category`) is measured
    /// exactly as documented, and a flat-spec packet (v1) is measured flat.
    /// The v1 flat-spec deviation — triple categories structurally starved
    /// at top_k = 5 — is disclosed in the evaluation record rather than
    /// silently corrected here. Fallback 5 covers hand-written partial
    /// specs only.
    fn top_k_for(&self, spec: &ScoringSpec) -> usize {
        if let Some(v) = spec.top_k_per_category.get(&self.category) {
            return *v;
        }
        spec.top_k.unwrap_or(5)
    }
}

// ---------------------------------------------------------------------------
// Evaluation mode
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum SearchPairOutcome {
    TransportError,
    ParityMatch(Value),
    ParityBreak(Value),
}

fn classify_search_pair(rest_status: u16, rest_raw: &str, mcp_raw: &str) -> SearchPairOutcome {
    if rest_status != 200 {
        return SearchPairOutcome::TransportError;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(rest_raw) else {
        return SearchPairOutcome::TransportError;
    };
    if !parsed["passages"].is_array() {
        return SearchPairOutcome::TransportError;
    }
    let Ok(mcp_parsed) = serde_json::from_str::<Value>(mcp_raw) else {
        return SearchPairOutcome::TransportError;
    };
    if crate::verification::is_adapter_transport_error(&mcp_parsed) {
        return SearchPairOutcome::TransportError;
    }
    if mcp_raw != rest_raw {
        SearchPairOutcome::ParityBreak(parsed)
    } else {
        SearchPairOutcome::ParityMatch(parsed)
    }
}

/// F5: caller-scoped citation verification cache so one caller's citation
/// openability outcome can never be reused for a different caller key.
type CitationVerificationCache = std::collections::HashMap<(String, String), (crate::verification::CitationPairOutcome, Option<(String, String)>)>;

fn citation_cache_key(caller_key: &str, token: &str) -> (String, String) {
    (caller_key.to_string(), token.to_string())
}

fn cache_lookup(
    cache: &CitationVerificationCache,
    caller_key: &str,
    token: &str,
) -> Option<(crate::verification::CitationPairOutcome, Option<(String, String)>)> {
    cache.get(&citation_cache_key(caller_key, token)).cloned()
}

fn cache_insert(
    cache: &mut CitationVerificationCache,
    caller_key: &str,
    token: &str,
    outcome: crate::verification::CitationPairOutcome,
    identity: Option<(String, String)>,
) {
    cache.insert(citation_cache_key(caller_key, token), (outcome, identity));
}

/// Conflict-surfacing correctness (M7): BOTH branches surface together, or
/// the engine terminally reports the unresolved contradiction. Zero branches
/// is never correct — the question is answerable, so an empty delivery is
/// retrieval failure, not truthful abstention (the abstain category measures
/// that). Exactly one branch silently settled remains the integrity failure
/// this category exists to catch.
fn conflict_surface_correct(present: usize, status: &str) -> bool {
    present >= 2 || status == "conflicting_evidence"
}

fn verify_citations(
    rest: &str,
    caller_key: &str,
    mcp: &mut Mcp,
    passages: &[Value],
    verification: &mut crate::verification::VerificationReport,
    cache: &mut CitationVerificationCache,
) {
    for p in passages {
        verification.evidence_items += 1;
        let token = p["citation"].as_str().unwrap_or("");
        if token.is_empty() {
            verification.record_missing_citations();
            continue;
        }
        let hit_pid = p["passage_id"].as_str().unwrap_or("");
        let hit_rev = p["revision"].as_str().unwrap_or("");
        if let Some((outcome, identity)) = cache_lookup(cache, caller_key, token) {
            verification.record_reference_reused(token, outcome);
            if identity.as_ref().is_some_and(|(pid, rev)| pid != hit_pid || rev != hit_rev) {
                verification.invalid_items += 1;
            }
            continue;
        }
        let rest_json = match ureq::get(&format!("{rest}/v1/citations/{token}")).set(mem_brand::AUTH_HEADER, caller_key).call() {
            Ok(r) => r.into_json::<Value>().unwrap_or(json!({"status": "rest_error"})),
            Err(_) => json!({"status": "rest_error"}),
        };
        let mcp_json = mcp.open(token);
        let outcome = crate::verification::validate_citation_pair_detailed(&rest_json, &mcp_json, token);
        let identity = serde_json::from_value::<mem_core::types::CitationOpen>(rest_json.clone())
            .ok()
            .map(|open| (open.passage_id, open.revision));
        verification.record_outcome(token, outcome);
        if identity.as_ref().is_some_and(|(pid, rev)| pid != hit_pid || rev != hit_rev) {
            verification.invalid_items += 1;
        } else if outcome.check() != crate::verification::CitationCheck::Verified {
            eprintln!("  [FAIL] citation {token} failed strict REST+MCP validation");
        }
        cache_insert(cache, caller_key, token, outcome, identity);
    }
}

struct TierMetrics {
    hits: usize,
    total: usize,
    chain_full: usize,
    chain_total: usize,
    lat: Vec<f64>,
}

impl TierMetrics {
    fn new() -> Self {
        Self { hits: 0, total: 0, chain_full: 0, chain_total: 0, lat: Vec::new() }
    }
}

pub fn run_multihop_eval(packet_dir: &str, config: &str, out_path: Option<&str>, validate_only: bool, funnel_only: bool) -> i32 {
    let packet = match load_packet(packet_dir) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("packet load: {e}");
            return 2;
        }
    };
    if validate_only {
        let (errors, warnings) = validate_packet(&packet);
        for w in &warnings {
            println!("  [warn] {w}");
        }
        if errors.is_empty() {
            println!("multihop-eval validation: PASS ({} questions)", packet.key.questions.len());
            return 0;
        }
        for e in errors.iter().take(40) {
            eprintln!("  [invalid] {e}");
        }
        eprintln!("multihop-eval validation: FAIL ({} errors)", errors.len());
        return 1;
    }

    // F3: run structural validation automatically in normal execution mode
    // (never only under --validate-only). Any contract violation returns
    // INCOMPLETE (exit 3) before running the battery.
    {
        let struct_errors = validate_packet_structure(&packet);
        if !struct_errors.is_empty() {
            for e in struct_errors.iter().take(40) {
                eprintln!("  [INCOMPLETE] {e}");
            }
            eprintln!("multihop-eval: INCOMPLETE — packet failed structural validation ({} errors)", struct_errors.len());
            return 3;
        }
    }

    // Measurement configuration: compact pool=8 (bridge genuinely outside the
    // L3 pool) vs default serving pool=32. Set BEFORE server spawn so the
    // child inherits the exact serving configuration.
    match config {
        "compact" => {
            std::env::set_var("MEM_RERANK_POOL", "8");
            std::env::set_var("MEM_EXPANDED_POOL_FLOOR", "8");
        }
        "default" => {
            std::env::set_var("MEM_RERANK_POOL", "32");
            std::env::set_var("MEM_EXPANDED_POOL_FLOOR", "64");
        }
        other => {
            eprintln!("unknown config {other} (expected compact|default)");
            return 2;
        }
    }

    // Certified-stack enforcement: the measurement is meaningless on a
    // degraded pipeline, so missing models are fatal in the server child
    // (inherited env) exactly as in every evaluation harness.
    std::env::set_var("MEM_REQUIRE_EMBEDDER", "1");
    std::env::set_var("MEM_REQUIRE_RERANKER", "1");
    std::env::set_var("MEM_REQUIRE_QA_VERIFIER", "1");

    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("multihop-eval.db");
    if let Err(e) = import_packet(&packet, &db) {
        eprintln!("import: {e}");
        return 3;
    }
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, json!({"keys":{
        "key-alpha":{"installation":"eval-alpha","projects":["alpha"],"owner":true},
        "key-beta":{"installation":"eval-beta","projects":["beta"],"owner":true}
    }}).to_string()).expect("policy");
    // Caller-key fidelity: the project mapping the harness writes into the
    // policy is the SAME mapping the question battery, citation verification
    // and funnel pass key on — never a hardcoded "alpha" assumption. Unknown
    // caller keys degrade to the empty project set (a genuine packet defect
    // the search layer then surfaces as missing evidence, never silent
    // cross-project visibility).
    let key_projects: std::collections::HashMap<String, Vec<String>> = [
        ("key-alpha".to_string(), vec!["alpha".to_string()]),
        ("key-beta".to_string(), vec!["beta".to_string()]),
    ]
    .into_iter()
    .collect();
    let server = spawn_server(&db, &policy);
    let rest = server.rest.clone();

    let written = match replay_facts(&packet, &rest) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("fact replay: {e}");
            return 3;
        }
    };
    println!("multihop-eval: {} facts replayed, {} questions, config {config}", written, packet.key.questions.len());

    // Denominator enforcement, same discipline as `bench run` gate mode: a
    // packet whose roster drifted from its frozen scoring spec is INCOMPLETE,
    // never PASS or FAIL — the spec's denominators are the measurement.
    {
        let mut denom_errors: Vec<String> = Vec::new();
        if packet.key.questions.len() != packet.spec.questions_total {
            denom_errors.push(format!("questions_total {} != key roster {}", packet.spec.questions_total, packet.key.questions.len()));
        }
        let mut actual: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for q in &packet.key.questions {
            *actual.entry(q.category.clone()).or_insert(0) += 1;
        }
        for (cat, want) in &packet.spec.categories {
            let got = actual.get(cat).copied().unwrap_or(0);
            if got != *want {
                denom_errors.push(format!("category {cat}: spec {want} != key roster {got}"));
            }
        }
        for cat in actual.keys() {
            if !packet.spec.categories.contains_key(cat) {
                denom_errors.push(format!("category {cat}: present in key but absent from spec"));
            }
        }
        if !denom_errors.is_empty() {
            for e in &denom_errors {
                eprintln!("  [INCOMPLETE] {e}");
            }
            eprintln!("multihop-eval: INCOMPLETE — packet/scoring-spec denominator mismatch");
            return 3;
        }
    }

    if funnel_only {
        // Fast diagnostic mode: skip the REST/MCP question battery entirely
        // and emit only the in-process funnel attribution pass with full
        // per-question detail — the root-cause instrument for retrieval
        // starvation work, an order of magnitude cheaper than a full eval.
        let mut drops: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut detail: Vec<Value> = Vec::new();
        let measured = funnel_attribution_pass(&db, &packet, &key_projects, &mut drops, &mut detail);
        let report = json!({
            "kind": "multihop-eval-funnel.v1", "packet": packet_dir, "config": config,
            "funnel_drops": drops, "funnel_questions_measured": measured,
            "funnel_detail": detail,
        });
        if let Some(out) = out_path {
            std::fs::write(out, serde_json::to_string_pretty(&report).expect("json")).expect("write report");
        } else {
            println!("{}", serde_json::to_string_pretty(&report).expect("json"));
        }
        return 0;
    }

    // One MCP client per distinct caller key in the packet — adapter parity
    // is measured per caller identity exactly like the REST arm, never
    // through a single hardcoded key.
    let mut mcp_clients: std::collections::HashMap<String, Mcp> = std::collections::HashMap::new();
    for q in &packet.key.questions {
        if !mcp_clients.contains_key(&q.caller_key) {
            mcp_clients.insert(q.caller_key.clone(), Mcp::spawn(&rest, &q.caller_key));
        }
    }
    let mut verification = crate::verification::VerificationReport::default();
    let mut citation_cache: CitationVerificationCache = std::collections::HashMap::new();
    let mut parity_total = 0usize;
    let mut parity_breaks = 0usize;
    let mut transport_errors = 0usize;

    let tiers = ["L3", "L4"];
    let mut cat_metrics: std::collections::HashMap<String, [TierMetrics; 2]> = std::collections::HashMap::new();
    let mut leaks: Vec<String> = Vec::new();
    let mut abstain_correct = 0usize;
    let mut abstain_total = 0usize;
    let mut conflict_correct = 0usize;
    let mut conflict_total = 0usize;
    let mut temporal_correct = 0usize;
    let mut temporal_total = 0usize;
    let mut details: Vec<Value> = Vec::new();

    for q in &packet.key.questions {
        let mut row = json!({"id": q.id, "category": q.category, "query": q.query});
        let entry = cat_metrics.entry(q.category.clone()).or_insert_with(|| [TierMetrics::new(), TierMetrics::new()]);
        for (ti, tier) in tiers.iter().enumerate() {
            let body = json!({
                "query": q.query, "as_of": q.as_of, "top_k": q.top_k_for(&packet.spec),
                "adaptive": true, "max_tier": tier,
                "include_abstained_passages": !q.strict,
                "include_execution_trace": true,
                "scope": q.scope,
            });
            let started = Instant::now();
            let (st, raw) = post_raw(&rest, &q.caller_key, "/v1/search", body.clone());
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            let mcp_raw = mcp_clients.get_mut(&q.caller_key).expect("spawned per key").tool_raw("search_context", body.clone());
            let parsed = match classify_search_pair(st, &raw, &mcp_raw) {
                SearchPairOutcome::TransportError => {
                    transport_errors += 1;
                    eprintln!("  [INCOMPLETE] {} {tier} transport error: status={st}", q.id);
                    continue;
                }
                SearchPairOutcome::ParityMatch(p) => {
                    parity_total += 1;
                    p
                }
                SearchPairOutcome::ParityBreak(p) => {
                    parity_total += 1;
                    parity_breaks += 1;
                    p
                }
            };
            if let Some(pp) = parsed["passages"].as_array() {
                verify_citations(&rest, &q.caller_key, mcp_clients.get_mut(&q.caller_key).expect("spawned per key"), pp, &mut verification, &mut citation_cache);
            }
            let ids: Vec<String> = parsed["passages"].as_array().map(|pp| pp.iter().filter_map(|p| p["passage_id"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            let status = parsed["status"].as_str().unwrap_or("").to_string();
            entry[ti].lat.push(elapsed);

            let tkey = format!("l{}", &tier[1..2]);
            row[format!("{tkey}_ids").as_str()] = json!(ids);
            row[format!("{tkey}_status").as_str()] = json!(status);
            row[format!("{tkey}_tier").as_str()] = parsed["execution"]["tier_executed"].clone();

            // Evidence recall: every required passage present.
            if !q.required_passage_ids.is_empty() {
                entry[ti].total += 1;
                let all_present = q.required_passage_ids.iter().all(|r| ids.contains(r));
                if all_present {
                    entry[ti].hits += 1;
                }
                row[format!("{tkey}_required_hit").as_str()] = json!(all_present);
                if !q.chain_passage_ids.is_empty() {
                    entry[ti].chain_total += 1;
                    if q.chain_passage_ids.iter().all(|r| ids.contains(r)) {
                        entry[ti].chain_full += 1;
                    }
                }
            }
            // Forbidden passages: any presence is a leak (either tier).
            for fbid in &q.forbidden_passage_ids {
                if ids.contains(fbid) {
                    leaks.push(format!("{} {} {fbid}", q.id, tier));
                }
            }
            // Temporal correctness (L4 verdict): required present AND forbidden absent.
            if q.category.starts_with("temporal") && tier == &"L4" {
                temporal_total += 1;
                let req_ok = q.required_passage_ids.iter().all(|r| ids.contains(r));
                let forb_ok = q.forbidden_passage_ids.iter().all(|f| !ids.contains(f));
                if req_ok && forb_ok {
                    temporal_correct += 1;
                }
            }
            // Abstain correctness (L4, strict).
            if q.expect == QuestionExpect::Abstain && tier == &"L4" {
                abstain_total += 1;
                if status == "insufficient_context" {
                    abstain_correct += 1;
                }
                row["l4_abstained"] = json!(status == "insufficient_context");
            }
            // Conflict correctness (L4).
            if tier == &"L4" && q.expect == QuestionExpect::ConflictNoTraverse {
                conflict_total += 1;
                if q.forbidden_passage_ids.iter().all(|f| !ids.contains(f)) {
                    conflict_correct += 1;
                }
            }
            if tier == &"L4" && q.expect == QuestionExpect::ConflictSurface {
                conflict_total += 1;
                let distinct_branches: std::collections::HashSet<&str> = q.conflict_branches.iter().map(String::as_str).collect();
                let present = distinct_branches.iter().filter(|b| ids.iter().any(|id| id == *b)).count();
                if conflict_surface_correct(present, &status) {
                    conflict_correct += 1;
                }
                row["l4_conflict_branches_present"] = json!(present);
            }
        }
        details.push(row);
    }

    // ---- Funnel attribution pass (in-process, capture_funnel, L4 only) ----
    let mut funnel_drops: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut funnel_detail: Vec<Value> = Vec::new();
    let funnel_pass = funnel_attribution_pass(&db, &packet, &key_projects, &mut funnel_drops, &mut funnel_detail);

    drop(server);

    // ---- Report assembly + expected vs measured denominator check (F3) ----
    let mut categories = json!({});
    let mut spec_failures: Vec<String> = Vec::new();
    let mut denom_failures: Vec<String> = Vec::new();
    let expected_temporal = packet.key.questions.iter().filter(|q| q.category.starts_with("temporal")).count();
    let expected_abstain = packet.key.questions.iter().filter(|q| q.expect == QuestionExpect::Abstain).count();
    let expected_conflict = packet.key.questions.iter().filter(|q| matches!(q.expect, QuestionExpect::ConflictNoTraverse | QuestionExpect::ConflictSurface)).count();
    if temporal_total < expected_temporal {
        denom_failures.push(format!("temporal denominator {temporal_total} < expected {expected_temporal}"));
    }
    if abstain_total < expected_abstain {
        denom_failures.push(format!("abstain denominator {abstain_total} < expected {expected_abstain}"));
    }
    if conflict_total < expected_conflict {
        denom_failures.push(format!("conflict denominator {conflict_total} < expected {expected_conflict}"));
    }
    for (cat, m) in &cat_metrics {
        let l3_recall = if m[0].total == 0 { 0.0 } else { m[0].hits as f64 / m[0].total as f64 };
        let l4_recall = if m[1].total == 0 { 0.0 } else { m[1].hits as f64 / m[1].total as f64 };
        let chain_l4 = if m[1].chain_total == 0 { 0.0 } else { m[1].chain_full as f64 / m[1].chain_total as f64 };
        let mut lat3 = m[0].lat.clone();
        let mut lat4 = m[1].lat.clone();
        lat3.sort_by(|a, b| a.partial_cmp(b).unwrap());
        lat4.sort_by(|a, b| a.partial_cmp(b).unwrap());
        categories[cat] = json!({
            "l3_recall": l3_recall, "l4_recall": l4_recall,
            "l3_hits": m[0].hits, "l4_hits": m[1].hits, "out_of": m[1].total,
            "l4_chain_completeness": chain_l4,
            "latency_ms": {
                "l3_p50": percentile(&lat3, 0.50), "l3_p95": percentile(&lat3, 0.95),
                "l4_p50": percentile(&lat4, 0.50), "l4_p95": percentile(&lat4, 0.95),
            },
        });
        if is_positive_category(cat) {
            let expected_cat = packet.spec.categories.get(cat).copied().unwrap_or(0);
            if m[1].total < expected_cat {
                denom_failures.push(format!("{cat}: measured denominator {} < expected {expected_cat}", m[1].total));
            }
            if l4_recall < packet.spec.min_l4_recall_evidence {
                spec_failures.push(format!("{cat}: L4 recall {l4_recall:.2} < {}", packet.spec.min_l4_recall_evidence));
            }
        }
    }
    let spec = &packet.spec;
    if leaks.len() > spec.negative_leaks_max {
        spec_failures.push(format!("negative-control leaks {} > {}", leaks.len(), spec.negative_leaks_max));
    }
    let abstain_frac = if abstain_total == 0 { 1.0 } else { abstain_correct as f64 / abstain_total as f64 };
    if abstain_frac < spec.abstain_correct_min_fraction {
        spec_failures.push(format!("abstain correctness {abstain_frac:.2} < {}", spec.abstain_correct_min_fraction));
    }
    let conflict_frac = if conflict_total == 0 { 1.0 } else { conflict_correct as f64 / conflict_total as f64 };
    if conflict_frac < spec.conflict_correct_min_fraction {
        spec_failures.push(format!("conflict correctness {conflict_frac:.2} < {}", spec.conflict_correct_min_fraction));
    }
    let temporal_frac = if temporal_total == 0 { 1.0 } else { temporal_correct as f64 / temporal_total as f64 };
    if temporal_frac < spec.temporal_correct_min_fraction {
        spec_failures.push(format!("temporal correctness {temporal_frac:.2} < {}", spec.temporal_correct_min_fraction));
    }
    let parity_rate = if parity_total == 0 { 1.0 } else { (parity_total - parity_breaks) as f64 / parity_total as f64 };
    if parity_rate < spec.adapter_parity_min_fraction {
        spec_failures.push(format!("adapter parity {parity_rate:.3} < {}", spec.adapter_parity_min_fraction));
    }
    let citation_integrity = if verification.citation_references == 0 {
        0.0
    } else {
        (verification.citation_references.saturating_sub(verification.invalid_items)) as f64 / verification.citation_references as f64
    };
    if citation_integrity < spec.citation_integrity_min_fraction {
        spec_failures.push(format!(
            "citation integrity {:.3} < {} ({} invalid/missing of {} references)",
            citation_integrity, spec.citation_integrity_min_fraction, verification.invalid_items, verification.citation_references
        ));
    }

    let verdict = if transport_errors > 0 || !denom_failures.is_empty() {
        for e in &denom_failures {
            eprintln!("  [INCOMPLETE] {e}");
        }
        "INCOMPLETE"
    } else if spec_failures.is_empty() {
        "PASS"
    } else {
        "FAIL"
    };
    let report = json!({
        "kind": "multihop-eval.v1",
        "packet": packet_dir,
        "config": config,
        "verdict": verdict,
        "spec_failures": spec_failures,
        "facts_written": written,
        "questions": packet.key.questions.len(),
        "categories": categories,
        "negative_control_leaks": leaks.len(),
        "leak_detail": leaks,
        "abstain": {"correct": abstain_correct, "total": abstain_total},
        "conflict": {"correct": conflict_correct, "total": conflict_total},
        "temporal": {"correct": temporal_correct, "total": temporal_total},
        "citation_integrity": citation_integrity,
        "adapter_parity": {"total": parity_total, "matched": parity_total - parity_breaks, "rate": parity_rate, "transport_errors": transport_errors},
        "citation_verification": {
            "invalid_items": verification.invalid_items,
            "references": verification.citation_references,
            "unique": verification.unique_citations,
        },
        "funnel_drops": funnel_drops,
        "funnel_questions_measured": funnel_pass,
        "funnel_detail": funnel_detail,
        "details": details,
    });
    println!("\nmultihop-eval summary ({config})");
    for (cat, m) in &cat_metrics {
        let l3 = if m[0].total == 0 { 0.0 } else { m[0].hits as f64 / m[0].total as f64 };
        let l4 = if m[1].total == 0 { 0.0 } else { m[1].hits as f64 / m[1].total as f64 };
        println!("  {cat:28} L3 {:.0}%  L4 {:.0}%  ({}/{})", l3 * 100.0, l4 * 100.0, m[1].hits, m[1].total);
    }
    println!("  negative leaks: {}   abstain: {}/{}   conflict: {}/{}   temporal: {}/{}", leaks.len(), abstain_correct, abstain_total, conflict_correct, conflict_total, temporal_correct, temporal_total);
    println!("  parity: {parity_rate:.3}   citations invalid: {}", verification.invalid_items);
    println!("  verdict: {verdict}");
    if let Some(path) = out_path {
        std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).expect("write report");
    }
    match verdict {
        "PASS" => 0,
        "FAIL" => 1,
        _ => 3,
    }
}

/// In-process funnel attribution for every question with required passages:
/// replay the L4 adaptive read against the same database with capture_funnel
/// and classify each required passage's drop stage (PR 1B attribution).
fn funnel_attribution_pass(db: &std::path::Path, packet: &Packet, key_projects: &std::collections::HashMap<String, Vec<String>>, drops: &mut std::collections::HashMap<String, usize>, detail: &mut Vec<Value>) -> usize {
    let store = match mem_core::store::Store::open(db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("  [warn] funnel pass store open failed: {e}");
            return 0;
        }
    };
    let mut measured = 0usize;
    for q in &packet.key.questions {
        // The funnel pass evaluates through the caller's own project
        // visibility exactly like the REST battery — hardcoding one project
        // would silently measure cross-project evidence the caller can
        // never see (or miss evidence it can).
        let projects: Vec<String> = key_projects.get(&q.caller_key).cloned().unwrap_or_default();
        if projects.is_empty() {
            eprintln!("  [warn] {} caller key {} has no project mapping — funnel pass skipped", q.id, q.caller_key);
            continue;
        }
        let cfg = mem_core::search::RetrievalConfig {
            capture_funnel: true,
            include_abstained_passages: true,
            ..mem_core::search::RetrievalConfig::default()
        };
        let top_k = q.top_k_for(&packet.spec);
        let out = mem_core::search::adaptive::search_adaptive_with_debug(
            &store, &q.query, &projects, &q.as_of, top_k, &q.scope, &cfg, mem_core::types::ExecutionTier::L4,
        );
        let Some((resp, _trace, debug)) = out.ok().flatten() else {
            continue;
        };
        measured += 1;
        let empty_funnel = mem_core::search::RetrievalFunnel::default();
        let funnel = debug.funnel.as_ref().unwrap_or(&empty_funnel);
        let delivered: Vec<String> = resp.passages.iter().map(|p| p.passage_id.clone()).collect();
        let mut req_detail = Vec::new();
        for req in &q.required_passage_ids {
            let stage = mem_core::search::classify_drop_stage(req, funnel, top_k, true);
            // A required passage absent from discovery AND recall channels is a
            // bridge-discovery miss (the spec's DroppedAtBridgeDiscovery label):
            // it was never found to begin with.
            let label = match stage {
                mem_core::search::DropStage::MissedRecall => "DroppedAtBridgeDiscovery".to_string(),
                other => format!("{other:?}"),
            };
            *drops.entry(label.clone()).or_insert(0) += 1;
            req_detail.push(json!({"passage_id": req, "stage": label}));
        }
        // Strict acceptance replay: the soft delivery pass above measures
        // retrieval, but abstention correctness is decided by strict
        // acceptance — replay with abstention enforced and capture the
        // decision plus its human-readable reasons so over-acceptance and
        // over-abstention are both attributable.
        let strict_cfg = mem_core::search::RetrievalConfig {
            capture_funnel: true,
            include_abstained_passages: false,
            ..mem_core::search::RetrievalConfig::default()
        };
        let strict_out = mem_core::search::adaptive::search_adaptive_with_debug(
            &store, &q.query, &projects, &q.as_of, top_k, &q.scope, &strict_cfg, mem_core::types::ExecutionTier::L4,
        );
        let (strict_status, strict_reasons, qa_detail) = match strict_out.ok().flatten() {
            Some((sresp, _strace, sdebug)) => {
                let reasons: Vec<String> = sdebug.trace.reasons.clone();
                let qa = json!({
                    "margin": sdebug.trace.qa_margin,
                    "span": sdebug.trace.qa_span,
                    "verdicts": sdebug.trace.qa_verdicts.iter().map(|v| json!({
                        "passage_id": v.0, "margin": v.1, "null_score": v.2, "span_score": v.3, "span": v.4,
                    })).collect::<Vec<_>>(),
                });
                (sresp.status.clone(), reasons, qa)
            }
            None => ("error".to_string(), Vec::new(), json!(null)),
        };
        detail.push(json!({
            "id": q.id, "category": q.category,
            "required": req_detail,
            "delivered": delivered,
            "l4_bridge_ids": funnel.l4_bridge_ids,
            "strict_status": strict_status,
            "strict_reasons": strict_reasons,
            "strict_qa": qa_detail,
        }));
    }
    measured
}

// ---------------------------------------------------------------
// M7 hardening unit tests.
// ---------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_surface_never_passes_on_zero_branches() {
        // Zero branches with an ordinary status is retrieval failure, never
        // correct surfacing — the pre-hardening scorer passed present == 0
        // because `present != 1` held vacuously.
        assert!(!conflict_surface_correct(0, "ok"));
        assert!(!conflict_surface_correct(0, "insufficient_context"));
        // The terminal conflict status is correct surfacing even with no
        // branch passages: the engine reports the contradiction itself.
        assert!(conflict_surface_correct(0, "conflicting_evidence"));
        // Exactly one branch silently settled — the integrity failure.
        assert!(!conflict_surface_correct(1, "ok"));
        assert!(conflict_surface_correct(1, "conflicting_evidence"));
        // Both branches together — correct regardless of status.
        assert!(conflict_surface_correct(2, "ok"));
        assert!(conflict_surface_correct(3, "ok"));
    }

    fn spec(flat: Option<usize>, per_cat: &[(&str, usize)]) -> ScoringSpec {
        ScoringSpec {
            questions_total: 0,
            categories: std::collections::HashMap::new(),
            min_l4_recall_evidence: 0.0,
            negative_leaks_max: 0,
            abstain_correct_min_fraction: 0.0,
            conflict_correct_min_fraction: 0.0,
            temporal_correct_min_fraction: 0.0,
            adapter_parity_min_fraction: 0.0,
            citation_integrity_min_fraction: 0.0,
            top_k: flat,
            top_k_per_category: per_cat.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    fn question(category: &str) -> KeyQuestion {
        KeyQuestion {
            id: "q".into(),
            category: category.into(),
            query: "q".into(),
            as_of: "2026-01-01".into(),
            scope: String::new(),
            caller_key: "key-alpha".into(),
            strict: false,
            expect: QuestionExpect::Evidence,
            required_passage_ids: vec![],
            chain_passage_ids: vec![],
            forbidden_passage_ids: vec![],
            conflict_branches: vec![],
        }
    }

    #[test]
    fn top_k_is_spec_driven_never_hardcoded() {
        // Per-category override wins when the spec documents it.
        let s = spec(Some(5), &[("hop2_triple", 8), ("hop3_chain_triple", 8)]);
        assert_eq!(question("hop2_triple").top_k_for(&s), 8);
        assert_eq!(question("hop3_chain_triple").top_k_for(&s), 8);
        assert_eq!(question("hop2_single").top_k_for(&s), 5);
        // Flat spec: every category reads flat — v1's frozen contract, the
        // deviation documented rather than silently corrected.
        let flat = spec(Some(5), &[]);
        assert_eq!(question("hop2_triple").top_k_for(&flat), 5);
        // Missing top_k falls back to 5 for hand-written partial specs.
        let partial = spec(None, &[]);
        assert_eq!(question("hop2_single").top_k_for(&partial), 5);
    }

    #[test]
    fn malformed_three_question_packet_fails_closed() {
        // Misspelled "abstian" must fail deserialization loudly.
        let bad_json = r#"{"questions":[
            {"id":"q1","category":"hop2_single","query":"q","as_of":"2026-01-01","caller_key":"key-alpha","expect":"evidence","required_passage_ids":[]},
            {"id":"q2","category":"missing_intermediate","query":"q","as_of":"2026-01-01","caller_key":"key-alpha","strict":true,"expect":"abstian"},
            {"id":"q3","category":"conflict_hop2","query":"q","as_of":"2026-01-01","caller_key":"key-alpha","expect":"conflict_surface","conflict_branches":["r1#p1"]}
        ]}"#;
        assert!(serde_json::from_str::<KeyFile>(bad_json).is_err(), "misspelled expect must fail packet load");

        // Even with valid expect spellings, empty required_passage_ids on a
        // positive question, non-strict abstain, and <2 conflict_branches must
        // all fail structural validation (blocking PASS in run mode too).
        let dir = tempfile::tempdir().unwrap();
        let pkt = Packet {
            dir: dir.path().to_path_buf(),
            manifest: Manifest { articles: vec![] },
            facts: FactsFile { operations: vec![] },
            key: KeyFile {
                questions: vec![
                    KeyQuestion { id: "q1".into(), category: "hop2_single".into(), query: "q".into(), as_of: "2026-01-01".into(), scope: String::new(), caller_key: "key-alpha".into(), strict: false, expect: QuestionExpect::Evidence, required_passage_ids: vec![], chain_passage_ids: vec![], forbidden_passage_ids: vec![], conflict_branches: vec![] },
                    KeyQuestion { id: "q2".into(), category: "missing_intermediate".into(), query: "q".into(), as_of: "2026-01-01".into(), scope: String::new(), caller_key: "key-alpha".into(), strict: false, expect: QuestionExpect::Abstain, required_passage_ids: vec![], chain_passage_ids: vec![], forbidden_passage_ids: vec![], conflict_branches: vec![] },
                    KeyQuestion { id: "q3".into(), category: "conflict_hop2".into(), query: "q".into(), as_of: "2026-01-01".into(), scope: String::new(), caller_key: "key-alpha".into(), strict: false, expect: QuestionExpect::ConflictSurface, required_passage_ids: vec![], chain_passage_ids: vec![], forbidden_passage_ids: vec![], conflict_branches: vec!["r1#p1".into()] },
                ],
            },
            spec: ScoringSpec {
                questions_total: 3,
                categories: [("hop2_single".into(), 1), ("missing_intermediate".into(), 1), ("conflict_hop2".into(), 1)].into_iter().collect(),
                min_l4_recall_evidence: 0.9,
                negative_leaks_max: 0,
                abstain_correct_min_fraction: 0.9,
                conflict_correct_min_fraction: 0.9,
                temporal_correct_min_fraction: 0.9,
                adapter_parity_min_fraction: 1.0,
                citation_integrity_min_fraction: 1.0,
                top_k: Some(5),
                top_k_per_category: std::collections::HashMap::new(),
            },
        };
        let errs = validate_packet_structure(&pkt);
        assert!(errs.iter().any(|e| e.contains("q1") && e.contains("required_passage_ids")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("q2") && e.contains("strict=true")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("q3") && e.contains("conflict_branches")), "{errs:?}");
    }

    #[test]
    fn citation_cache_is_isolated_across_caller_keys() {
        let mut cache: CitationVerificationCache = std::collections::HashMap::new();
        let valid = json!({
            "citation": "tok1", "passage_id": "r1#p1", "revision": "r1",
            "article_id": "a", "section": "lead", "text": "t",
            "source": {"article_id": "a", "title": "t", "publisher": "p", "url": "u", "revision_url": "ru", "license": "l"}
        });
        let ok = crate::verification::validate_citation_pair_detailed(&valid, &valid, "tok1");
        let denied = crate::verification::validate_citation_pair_detailed(
            &json!({"status":"error"}),
            &json!({"status":"error"}),
            "tok1",
        );
        cache_insert(&mut cache, "key-alpha", "tok1", ok, Some(("r1#p1".into(), "r1".into())));
        assert!(cache_lookup(&cache, "key-beta", "tok1").is_none(), "beta must not reuse alpha cache entry");
        cache_insert(&mut cache, "key-beta", "tok1", denied, None);
        assert_eq!(cache_lookup(&cache, "key-alpha", "tok1").unwrap().0.check(), crate::verification::CitationCheck::Verified);
        assert_ne!(cache_lookup(&cache, "key-beta", "tok1").unwrap().0.check(), crate::verification::CitationCheck::Verified);
    }

    #[test]
    fn r3_strict_category_allowlist_distinct_branches_and_locators() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "text").unwrap();
        let manifest = Manifest {
            articles: vec![ManifestArticle {
                article_id: "a".into(), revision: "r-c1-00-b".into(), sha256: String::new(),
                bytes: 4, file: "a.txt".into(), project: "alpha".into(),
            }],
        };
        let base_spec = |cats: &[(&str, usize)]| ScoringSpec {
            questions_total: cats.iter().map(|(_, n)| *n).sum(),
            categories: cats.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            min_l4_recall_evidence: 0.9, negative_leaks_max: 0,
            abstain_correct_min_fraction: 0.9, conflict_correct_min_fraction: 0.9,
            temporal_correct_min_fraction: 0.9, adapter_parity_min_fraction: 1.0,
            citation_integrity_min_fraction: 1.0, top_k: Some(5),
            top_k_per_category: std::collections::HashMap::new(),
        };
        // 1. Duplicate conflict_branches fails structural validation.
        let dup = Packet {
            dir: dir.path().to_path_buf(),
            manifest: Manifest { articles: manifest.articles.iter().map(|a| ManifestArticle { article_id: a.article_id.clone(), revision: a.revision.clone(), sha256: a.sha256.clone(), bytes: a.bytes, file: a.file.clone(), project: a.project.clone() }).collect() },
            facts: FactsFile { operations: vec![] },
            key: KeyFile { questions: vec![KeyQuestion {
                id: "q-dup".into(), category: "conflict_hop2".into(), query: "q".into(),
                as_of: "2026-01-01".into(), scope: String::new(), caller_key: "key-alpha".into(),
                strict: false, expect: QuestionExpect::ConflictSurface,
                required_passage_ids: vec![], chain_passage_ids: vec![], forbidden_passage_ids: vec![],
                conflict_branches: vec!["r-c1-00-b#p1".into(), "r-c1-00-b#p1".into()],
            }]},
            spec: base_spec(&[("conflict_hop2", 1)]),
        };
        let dup_errs = validate_packet_structure(&dup);
        assert!(dup_errs.iter().any(|e| e.contains("duplicate conflict_branches")), "{dup_errs:?}");

        // 2. Unknown category "hop2_singel" fails even when spec.categories matches the typo.
        let mut bad_top_k_spec = base_spec(&[("hop2_singel", 1)]);
        bad_top_k_spec.top_k_per_category.insert("hop2_bad_override".into(), 8);
        let typo = Packet {
            dir: dir.path().to_path_buf(),
            manifest: Manifest { articles: manifest.articles.iter().map(|a| ManifestArticle { article_id: a.article_id.clone(), revision: a.revision.clone(), sha256: a.sha256.clone(), bytes: a.bytes, file: a.file.clone(), project: a.project.clone() }).collect() },
            facts: FactsFile { operations: vec![] },
            key: KeyFile { questions: vec![KeyQuestion {
                id: "q-typo".into(), category: "hop2_singel".into(), query: "q".into(),
                as_of: "2026-01-01".into(), scope: String::new(), caller_key: "key-alpha".into(),
                strict: false, expect: QuestionExpect::Evidence,
                required_passage_ids: vec!["r-c1-00-b#p1".into()], chain_passage_ids: vec![],
                forbidden_passage_ids: vec![], conflict_branches: vec![],
            }]},
            spec: bad_top_k_spec,
        };
        let typo_errs = validate_packet_structure(&typo);
        assert!(typo_errs.iter().any(|e| e.contains("hop2_singel") && e.contains("unknown category")), "{typo_errs:?}");
        assert!(typo_errs.iter().any(|e| e.contains("hop2_bad_override") && e.contains("unknown category")), "{typo_errs:?}");

        // 3. Malformed passage locators (missing #p<n> and non-numeric #px) fail validation.
        let bad_loc = Packet {
            dir: dir.path().to_path_buf(),
            manifest,
            facts: FactsFile { operations: vec![] },
            key: KeyFile { questions: vec![KeyQuestion {
                id: "q-loc".into(), category: "hop2_single".into(), query: "q".into(),
                as_of: "2026-01-01".into(), scope: String::new(), caller_key: "key-alpha".into(),
                strict: false, expect: QuestionExpect::Evidence,
                required_passage_ids: vec!["r-c1-00-b".into(), "r-c1-00-b#px".into(), "r-c1-00-b#p0".into()],
                chain_passage_ids: vec![], forbidden_passage_ids: vec![], conflict_branches: vec![],
            }]},
            spec: base_spec(&[("hop2_single", 1)]),
        };
        let loc_errs = validate_packet_structure(&bad_loc);
        assert!(loc_errs.iter().any(|e| e.contains("\"r-c1-00-b\"") && e.contains("invalid passage locator")), "{loc_errs:?}");
        assert!(loc_errs.iter().any(|e| e.contains("#px") && e.contains("invalid passage locator")), "{loc_errs:?}");
        assert!(loc_errs.iter().any(|e| e.contains("#p0") && e.contains("invalid passage locator")), "{loc_errs:?}");
    }
}
