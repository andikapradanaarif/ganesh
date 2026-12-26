//! Thin local MCP bridge: stdio JSON-RPC server forwarding to the REST service.
//! Implements initialize, tools/list and tools/call with these tools:
//!   search_context {query}  -> POST /v1/search
//!   memory_recall {query} -> POST /v1/memory/recall
//!   memory_timeline {subject} -> POST /v1/memory/timeline
//!   memory_diff {since} -> POST /v1/memory/diff
//!   search_facts {query} -> POST /v1/facts/search
//!   get_entity_profile {query} -> POST /v1/facts/profile
//!   open_citation {citation} -> GET /v1/citations/{token}
//!   get_brief {project} -> POST /v1/brief
//!   save_checkpoint -> POST /v1/checkpoints
//!   publish_lesson -> POST /v1/lessons
//!   report_outcome -> POST /v1/events/use
//! The bridge adds no retrieval logic of its own; the service makes the one
//! access decision for both adapters.
//!
//! Environment:
//!   MEM_REST_URL  base URL of the REST service, e.g. http://127.0.0.1:4315

use serde_json::{json, Value};
use std::io::{BufRead, Write};

const PROTOCOL_VERSION: &str = "2024-11-05";

fn main() {
    let base = mem_brand::env_var("REST_URL").unwrap_or_else(|_| "http://127.0.0.1:4315".into());
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();

        match method {
            "initialize" => {
                if let Some(id) = id {
                    respond(&mut out, id, json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": mem_brand::MCP_BIN, "version": "0.1.0" }
                    })).ok();
                }
            }
            "notifications/initialized" => {}
            "ping" => {
                // JSON-RPC ping is a request, not a notification: when it
                // carries an id the client expects an (empty) result.
                if let Some(id) = id {
                    respond(&mut out, id, json!({})).ok();
                }
            }
            "tools/list" => {
                if let Some(id) = id {
                    respond(&mut out, id, json!({
                        "tools": [
                            {
                                "name": "search_context",
                                "description": "Search the memory corpus. Returns up to top_k passages with citations (default 3, up to 15), or explicit insufficient_context.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "query": { "type": "string" },
                                        "as_of": { "type": "string", "description": "Optional ISO date (YYYY-MM-DD) for a historical read." },
                                        "top_k": { "type": "integer", "description": "Passages to return (default 3, up to 15)." },
                                        "include_abstained_passages": { "type": "boolean", "description": "Opt-in: when retrieval abstains, still return eligible passages with explicit insufficient_context status and confidence." },
                                        "scope": { "type": "string", "description": "Optional applicability scope for scoped supersession (e.g. staging, canary). Takes precedence over query-text scope derivation." },
                                        "active_project": { "type": "string", "description": "The project you are acting for — telemetry-only, never affects visibility. Required for correct cross-project attribution when your credential holds multiple projects." },
                                        "adaptive": { "type": "boolean", "description": "Opt-in adaptive execution ladder (L0 exact lexical to L4 deterministic multi-hop). Default false: the unchanged legacy pipeline." },
                                        "max_tier": { "type": "string", "enum": ["L0", "L1", "L2", "L3", "L4"], "description": "Optional cap on the adaptive ladder. Requires adaptive: true." },
                                        "include_execution_trace": { "type": "boolean", "description": "Attach the typed ExecutionTrace observability object to the response." },
                                        "include_completeness": { "type": "boolean", "description": "Attach the M4-C evidence-obligation completeness certificate to the response." }
                                    },
                                    "required": ["query"]
                                }
                            },
                            {
                                "name": "search_facts",
                                "description": "Search durable grounded facts. Returns latest or historical beliefs with verified Tier-1 citations, explicit conflict status, or insufficient_context. Pure forwarder for POST /v1/facts/search.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "query": { "type": "string" },
                                        "as_of": { "type": "string", "description": "ISO date (YYYY-MM-DD) for the factual valid-time read." },
                                        "scope": { "type": "string" },
                                        "include_archived": { "type": "boolean" },
                                        "top_k": { "type": "integer" },
                                        "include_aggregations": { "type": "boolean", "description": "Attach M4-C advisory structured aggregations over the matched surviving effective facts." }
                                    },
                                    "required": ["query"]
                                }
                            },
                            {
                                "name": "explain_fact",
                                "description": "Deterministic belief diagnostics for one fact: effective belief status, support-group satisfaction, eligible assertions with citations, connected edges, stale-premise alerts and ranking bias. Pure forwarder for POST /v1/explain.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "fact_id": { "type": "string" },
                                        "subject": { "type": "string" },
                                        "predicate": { "type": "string" },
                                        "query": { "type": "string" },
                                        "as_of": { "type": "string" },
                                        "scope": { "type": "string" },
                                        "include_metrics": { "type": "boolean" }
                                    }
                                }
                            },
                            {
                                "name": "get_entity_profile",
                                "description": "Deterministic citation-grounded entity profiles for a query. Optional token-budgeted packing, relevance filtering and evidence-gap gating: token_budget, intent_gate, evidence_gap_only, exclude_fact_ids, exclude_citations, min_relevance. Pure forwarder for POST /v1/facts/profile.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "query": { "type": "string" },
                                        "as_of": { "type": "string", "description": "ISO date (YYYY-MM-DD) for the factual valid-time read." },
                                        "scope": { "type": "string" },
                                        "include_archived": { "type": "boolean" },
                                        "max_facts_per_entity": { "type": "integer" },
                                        "token_budget": { "type": "integer", "description": "Hard whole-item token budget for the rendered entity_profiles JSON (max 32768). 0 gates the profile out deterministically." },
                                        "intent_gate": { "type": "boolean", "description": "Gate out structurally profile-free queries before any retrieval work." },
                                        "evidence_gap_only": { "type": "boolean", "description": "Attach only when at least one relevant item carries net-new citation evidence beyond exclude_citations." },
                                        "exclude_fact_ids": { "type": "array", "items": { "type": "string" }, "description": "Caller-already-retrieved fact IDs to subtract from profile output." },
                                        "exclude_citations": { "type": "array", "items": { "type": "string" }, "description": "Caller-already-retrieved passage citation tokens used to measure passage overlap." },
                                        "min_relevance": { "type": "number", "description": "Optional override for the relevance score floor." }
                                    },
                                    "required": ["query"]
                                }
                            },
                            {
                                "name": "submit_feedback",
                                "description": "Submit split feedback: kind ranking (helpful/irrelevant tie-breaker, never overrides truth) or kind belief (owner-only confirm/dispute/correct/retract with grounded Tier-1 support). Pure forwarder for POST /v1/feedback.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "kind": { "type": "string", "description": "ranking | belief" },
                                        "project": { "type": "string" },
                                        "target_kind": { "type": "string" },
                                        "target_id": { "type": "string" },
                                        "signal": { "type": "string" },
                                        "scope": { "type": "string" },
                                        "fact_id": { "type": "string" },
                                        "action": { "type": "string", "description": "confirm | dispute | correct | retract" },
                                        "object_text": { "type": "string" },
                                        "valid_from": { "type": "string" },
                                        "supports": { "type": "array" },
                                        "support_groups": { "type": "array" },
                                        "reason": { "type": "string" }
                                    },
                                    "required": ["kind", "project"]
                                }
                            },
                            {
                                "name": "memory_recall",
                                "description": "One-shot memory composition: adaptive passage search with completeness certificate, evidence-gap entity profile and optional advisory aggregations in a single response. Pure forwarder for POST /v1/memory/recall.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "query": { "type": "string" },
                                        "as_of": { "type": "string", "description": "ISO date (YYYY-MM-DD) for the valid-time read." },
                                        "scope": { "type": "string" },
                                        "top_k": { "type": "integer", "description": "Passages to return (default 5, 1..=24)." },
                                        "adaptive": { "type": "boolean", "description": "Adaptive execution ladder; default true." },
                                        "max_tier": { "type": "string", "enum": ["L0", "L1", "L2", "L3", "L4"] },
                                        "include_abstained_passages": { "type": "boolean" },
                                        "include_completeness": { "type": "boolean", "description": "Default true." },
                                        "include_profile": { "type": "boolean", "description": "Default true." },
                                        "profile_token_budget": { "type": "integer", "description": "Default 600, max 32768." },
                                        "include_aggregations": { "type": "boolean" },
                                        "include_execution_trace": { "type": "boolean" },
                                        "active_project": { "type": "string", "description": "Telemetry-only attribution, never affects visibility." }
                                    },
                                    "required": ["query"]
                                }
                            },
                            {
                                "name": "memory_timeline",
                                "description": "Deterministic truth-native valid-time history of one entity: every surviving grounded belief row in chronological order — active, superseded, conflicted and dated episodes with openable citations. Pure forwarder for POST /v1/memory/timeline.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "subject": { "type": "string", "description": "Entity name or alias (required)." },
                                        "predicate": { "type": "string" },
                                        "scope": { "type": "string" },
                                        "from": { "type": "string", "description": "ISO date window start (YYYY-MM-DD)." },
                                        "to": { "type": "string", "description": "ISO date window end (YYYY-MM-DD)." },
                                        "as_of": { "type": "string", "description": "ISO date (YYYY-MM-DD) for the valid-time read." },
                                        "limit": { "type": "integer", "description": "Entries cap (default 50, 1..=200)." }
                                    },
                                    "required": ["subject"]
                                }
                            },
                            {
                                "name": "memory_diff",
                                "description": "Deterministic dual-resolution diff of effective beliefs between two valid-time points: added, removed and updated single-slot transitions with the citation-openability invariant enforced at until. Pure forwarder for POST /v1/memory/diff.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "since": { "type": "string", "description": "ISO date window start (YYYY-MM-DD, required)." },
                                        "until": { "type": "string", "description": "ISO date window end (YYYY-MM-DD, default now)." },
                                        "subject": { "type": "string" },
                                        "predicate": { "type": "string" },
                                        "scope": { "type": "string" },
                                        "limit": { "type": "integer", "description": "Changes cap (default 50, 1..=200)." }
                                    },
                                    "required": ["since"]
                                }
                            },
                            {
                                "name": "open_citation",
                                "description": "Open a citation token returned by search_context. Resolves to the passage at the exact source revision, permission re-checked.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "citation": { "type": "string" },
                                        "active_project": { "type": "string", "description": "The project you are acting for — telemetry-only attribution, as in search_context." }
                                    },
                                    "required": ["citation"]
                                }
                            },
                            {
                                "name": "get_brief",
                                "description": "Compact startup brief for the active project: latest checkpoint(s) with objective/last verified action/blocker/next step, plus the permitted lesson trigger map. Call at session start before exploring.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "project": { "type": "string" },
                                        "as_of": { "type": "string", "description": "Optional ISO date (YYYY-MM-DD) for a historical read." },
                                        "scope": { "type": "string", "description": "Optional applicability scope filter." }
                                    },
                                    "required": ["project"]
                                }
                            },
                            {
                                "name": "save_checkpoint",
                                "description": "Save a working-memory checkpoint at a meaningful work boundary. Supply a stable event_id so retries are safe. Observed-status checkpoints require tier-1 support references or inline evidence.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "event_id": { "type": "string", "description": "Stable event identity, e.g. evt-<timestamp>-<n>." },
                                        "project": { "type": "string" },
                                        "scope": { "type": "string" },
                                        "objective": { "type": "string" },
                                        "completed_work": { "type": "string" },
                                        "last_verified_action": { "type": "string" },
                                        "blocker": { "type": "string" },
                                        "next_step": { "type": "string" },
                                        "workspace_rev": { "type": "string" },
                                        "verification_status": { "type": "string", "enum": ["observed", "proposed", "unverified"] },
                                        "supports": { "type": "array", "items": { "type": "string" }, "description": "Tier-1 evidence revision ids grounding this checkpoint, in the project-namespaced shape ev-<project>-<event-id>." },
                                        "supersedes": { "type": "string", "description": "Checkpoint revision this one replaces." },
                                        "inline_evidence": { "type": "object", "description": "Optional verbatim evidence excerpt imported atomically as tier-1 support." }
                                    },
                                    "required": ["event_id", "project", "objective", "verification_status"]
                                }
                            },
                            {
                                "name": "publish_lesson",
                                "description": "Publish a reusable lesson: imperative 'Use when...' trigger, local check, what was tried and outcome. Cross-project audience requires tier-1 grounding. Body cap 1200 bytes.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "event_id": { "type": "string" },
                                        "project": { "type": "string" },
                                        "audience": { "type": "array", "items": { "type": "string" }, "description": "Additional projects permitted to read the published lesson." },
                                        "category": { "type": "string", "enum": ["task", "user", "environment"] },
                                        "scope": { "type": "string" },
                                        "use_when": { "type": "string", "description": "Imperative trigger of the form 'Use when...'." },
                                        "check_locally": { "type": "string", "description": "What the receiving agent must verify locally before applying." },
                                        "what_was_tried": { "type": "string" },
                                        "outcome": { "type": "string" },
                                        "verification_status": { "type": "string", "enum": ["observed", "proposed", "unverified"] },
                                        "supports": { "type": "array", "items": { "type": "string" } },
                                        "supersedes": { "type": "string" },
                                        "claim_key": { "type": "string" },
                                        "inline_evidence": { "type": "object" }
                                    },
                                    "required": ["event_id", "project", "category", "use_when", "check_locally", "what_was_tried", "outcome", "verification_status"]
                                }
                            },
                            {
                                "name": "report_outcome",
                                "description": "Report evidence of use for a delivered memory: helpful, unhelpful, declined, or used without valence. Optional note. Feedback is optional but never invented.",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "revision": { "type": "string" },
                                        "project": { "type": "string" },
                                        "outcome": { "type": "string", "enum": ["used", "helpful", "unhelpful", "declined"] },
                                        "note": { "type": "string" }
                                    },
                                    "required": ["revision", "project", "outcome"]
                                }
                            }
                        ]
                    })).ok();
                }
            }
            "tools/call" => {
                if let Some(id) = id {
                    let name = msg.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
                    let args = msg.pointer("/params/arguments").cloned().unwrap_or(json!({}));
                    let result = call_tool(&base, name, &args);
                    respond(&mut out, id, result).ok();
                }
            }
            _ => {
                if let Some(id) = id {
                    respond_error(&mut out, id, -32601, "method not found").ok();
                }
            }
        }
    }
}

/// Minimal percent-encoding for query-parameter values: everything outside
/// the unreserved set is hex-encoded, so caller-controlled values can never
/// inject additional parameters.
fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Pure search-request construction — extracted so forwarding fidelity is
/// unit-testable without a live server.
/// Pure search request construction — an exact allowlist forwarder. Every
/// field passes verbatim so malformed input (`max_tier: "L99"`,
/// `adaptive: "yes"`, `max_tier` without `adaptive`) reaches REST validation
/// and comes back as a tool error instead of being silently dropped or
/// coerced. `key` and `project` are deliberately absent from the allowlist:
/// credentials and project scope can never be smuggled through tool
/// arguments.
fn search_body(args: &Value) -> Value {
    forward_body(args, &[
        "query", "as_of", "scope", "top_k", "include_abstained_passages",
        "active_project", "adaptive", "max_tier", "include_execution_trace",
        "include_completeness",
    ])
}

/// Pure fact-search request construction. The service owns validation,
/// visibility and temporal semantics; MCP only copies the supported fields.
fn facts_search_body(args: &Value) -> Value {
    // Exact allowlist forwarding, symmetric with search_context: valid input
    // is byte-identical to the historical typed extraction, while malformed
    // input (`include_aggregations: "yes"`, `top_k: -1`) reaches REST
    // validation and surfaces as a tool error instead of being silently
    // dropped. `key`/`project` can never be smuggled through tool arguments.
    forward_body(args, &[
        "query", "as_of", "scope", "include_archived", "top_k", "include_aggregations",
    ])
}

/// Pure entity-profile request construction — an exact allowlist forwarder.
/// Every field passes verbatim so malformed input (`token_budget: -1`,
/// `"0"`, scalar exclusion lists) reaches REST validation and comes back as
/// a tool error instead of being silently dropped into an unbudgeted
/// request. `key` and `project` are deliberately absent from the allowlist:
/// credentials and project scope can never be smuggled through tool
/// arguments.
fn entity_profile_body(args: &Value) -> Value {
    forward_body(args, &[
        "query", "as_of", "scope", "include_archived", "max_facts_per_entity",
        "token_budget", "intent_gate", "evidence_gap_only",
        "exclude_fact_ids", "exclude_citations", "min_relevance",
    ])
}

/// Citation-open URL with the telemetry attestation — percent-encoded so
/// caller-controlled values can never inject extra query parameters.
fn citation_url(base: &str, token: &str, args: &Value) -> String {
    // The token is caller-supplied MCP input exactly like active_project:
    // interpolated raw, a crafted value containing ?, # or ../ could smuggle
    // query parameters or traverse paths on an authenticated request.
    // Percent-encoding is a no-op for valid 24-char hex tokens.
    let token = url_encode(token);
    match args.get("active_project").and_then(Value::as_str) {
        Some(ap) if !ap.is_empty() => format!("{base}/v1/citations/{token}?active_project={}", url_encode(ap)),
        _ => format!("{base}/v1/citations/{token}"),
    }
}

fn call_tool(base: &str, name: &str, args: &Value) -> Value {
    match name {
        "search_context" => {
            let body = search_body(args);
            // Credentials travel in the header, never in the JSON body:
            // request bodies are logged, cached and forwarded far more
            // casually than headers, and a key in a body field is a key at rest.
            let mut req = ureq::post(&format!("{base}/v1/search"));
            if let Ok(key) = mem_brand::env_var("API_KEY") {
                if !key.is_empty() {
                    req = req.set(mem_brand::AUTH_HEADER, &key);
                }
            }
            match req.send_json(body) {
                Ok(resp) => match resp.into_string() {
                    // Exact raw-byte forwarding (S9): validate JSON syntax,
                    // pass the wire text verbatim — no re-serialization
                    // drift, no field reordering.
                    Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                        Ok(_) => tool_text(&raw),
                        Err(e) => tool_error(&format!("decode: {e}")),
                    },
                    Err(e) => tool_error(&format!("decode: {e}")),
                },
                Err(e) => tool_error(&format!("rest: {e}")),
            }
        }
        "search_facts" => {
            post_json(base, "/v1/facts/search", facts_search_body(args))
        }
        "get_entity_profile" => {
            post_json(base, "/v1/facts/profile", entity_profile_body(args))
        }
        "explain_fact" => {
            post_json(base, "/v1/explain", forward_body(args, &[
                "fact_id", "subject", "predicate", "query", "as_of", "scope",
                "include_metrics",
            ]))
        }
        "submit_feedback" => {
            post_json(base, "/v1/feedback", forward_body(args, &[
                "kind", "project", "target_kind", "target_id", "signal", "scope",
                "fact_id", "action", "object_text", "valid_from", "supports", "support_groups", "reason",
            ]))
        }
        "memory_recall" => {
            // Exact allowlist forwarding: malformed input reaches REST
            // validation and surfaces as a tool error; `key`/`project` can
            // never be smuggled through tool arguments.
            post_json(base, "/v1/memory/recall", forward_body(args, &[
                "query", "as_of", "scope", "top_k", "adaptive", "max_tier",
                "include_abstained_passages", "include_completeness", "include_profile",
                "profile_token_budget", "include_aggregations", "include_execution_trace",
                "active_project",
            ]))
        }
        "memory_timeline" => {
            post_json(base, "/v1/memory/timeline", forward_body(args, &[
                "subject", "predicate", "scope", "from", "to", "as_of", "limit",
            ]))
        }
        "memory_diff" => {
            post_json(base, "/v1/memory/diff", forward_body(args, &[
                "since", "until", "subject", "predicate", "scope", "limit",
            ]))
        }
        "open_citation" => {
            let token = args.get("citation").and_then(Value::as_str).unwrap_or("");
            let url = citation_url(base, token, args);
            // Credentials travel in the header, never in the URL query string
            // (URLs end up in proxy/server logs; keys must not).
            let mut req = ureq::get(&url);
            if let Ok(key) = mem_brand::env_var("API_KEY") {
                if !key.is_empty() {
                    req = req.set(mem_brand::AUTH_HEADER, &key);
                }
            }
            match req.call() {
                Ok(resp) => match resp.into_string() {
                    Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                        Ok(_) => tool_text(&raw),
                        Err(e) => tool_error(&format!("decode: {e}")),
                    },
                    Err(e) => tool_error(&format!("decode: {e}")),
                },
                Err(ureq::Error::Status(404, _)) => tool_error("citation not found or not permitted"),
                Err(e) => tool_error(&format!("rest: {e}")),
            }
        }
        "get_brief" => {
            let mut body = json!({});
            for f in ["project", "as_of", "scope"] {
                if let Some(v) = args.get(f).and_then(Value::as_str) {
                    body[f] = json!(v);
                }
            }
            post_json(base, "/v1/brief", body)
        }
        "save_checkpoint" => {
            post_json(base, "/v1/checkpoints", forward_body(args, &[
                "event_id", "project", "scope", "objective", "completed_work", "last_verified_action",
                "blocker", "next_step", "workspace_rev", "verification_status", "supports", "supersedes",
                "inline_evidence",
            ]))
        }
        "publish_lesson" => {
            post_json(base, "/v1/lessons", forward_body(args, &[
                "event_id", "project", "audience", "category", "scope", "use_when", "check_locally",
                "what_was_tried", "outcome", "verification_status", "supports", "supersedes", "claim_key",
                "inline_evidence",
            ]))
        }
        "report_outcome" => {
            post_json(base, "/v1/events/use", forward_body(args, &["revision", "project", "outcome", "note"]))
        }
        _ => tool_error(&format!("unknown tool: {name}")),
    }
}

/// Copy the named fields verbatim from the MCP arguments into the REST body —
/// the bridge forwards, the service validates.
fn forward_body(args: &Value, fields: &[&str]) -> Value {
    let mut body = json!({});
    for f in fields {
        if let Some(v) = args.get(*f) {
            body[*f] = v.clone();
        }
    }
    body
}

/// POST one JSON body with header credentials and decode the response. The
/// service receipt/error payload passes through unchanged — the bridge adds
/// no logic of its own.
fn post_json(base: &str, path: &str, body: Value) -> Value {
    let mut req = ureq::post(&format!("{base}{path}"));
    if let Ok(key) = mem_brand::env_var("API_KEY") {
        if !key.is_empty() {
            req = req.set(mem_brand::AUTH_HEADER, &key);
        }
    }
    match req.send_json(body) {
        Ok(resp) => match resp.into_string() {
            // Forward the exact raw bytes the REST adapter emitted (S9):
            // re-serializing through Value reorders nothing semantically but
            // can drift f64 rendering by 1 ULP and loses byte parity, so the
            // wire text is validated for JSON syntax and passed verbatim.
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(_) => tool_text(&raw),
                Err(e) => tool_error(&format!("decode: {e}")),
            },
            Err(e) => tool_error(&format!("decode: {e}")),
        },
        Err(ureq::Error::Status(code, resp)) => {
            let detail = resp.into_json::<Value>().ok().and_then(|v| v.get("error").and_then(Value::as_str).map(String::from)).unwrap_or_default();
            tool_error(&format!("rest {code}: {detail}"))
        }
        Err(e) => tool_error(&format!("rest: {e}")),
    }
}

fn tool_text(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn tool_error(msg: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
}

fn respond(out: &mut impl Write, id: Value, result: Value) -> std::io::Result<()> {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let line = serde_json::to_string(&msg).unwrap_or_else(|_| "{}".to_string());
    writeln!(out, "{line}")?;
    out.flush()
}

fn respond_error(out: &mut impl Write, id: Value, code: i64, message: &str) -> std::io::Result<()> {
    let msg = json!({
        "jsonrpc": "2.0", "id": id,
        "error": { "code": code, "message": message }
    });
    let line = serde_json::to_string(&msg).unwrap_or_else(|_| "{}".to_string());
    writeln!(out, "{line}")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::{citation_url, facts_search_body, search_body};
    use serde_json::json;

    #[test]
    fn active_project_forwarded_in_search_body() {
        // MED #2 regression: multi-project agents disambiguate their
        // recipient context through active_project — dropping it in the
        // bridge would silently misattribute every cross-project delivery.
        let body = search_body(&json!({"query": "q", "active_project": "project-b", "top_k": 5, "include_abstained_passages": true}));
        assert_eq!(body["active_project"], json!("project-b"));
        assert_eq!(body["top_k"], json!(5));
        assert_eq!(body["include_abstained_passages"], json!(true));
        // absent when not supplied — never invented
        let bare = search_body(&json!({"query": "q"}));
        assert!(bare.get("active_project").is_none());
    }

    #[test]
    fn facts_search_body_forwards_supported_fields_verbatim() {
        let body = facts_search_body(&json!({
            "query": "Where does Alice live?", "as_of": "2026-01-01", "scope": "prod",
            "include_archived": true, "top_k": 7
        }));
        assert_eq!(body["query"], json!("Where does Alice live?"));
        assert_eq!(body["as_of"], json!("2026-01-01"));
        assert_eq!(body["scope"], json!("prod"));
        assert_eq!(body["include_archived"], json!(true));
        assert_eq!(body["top_k"], json!(7));
        assert!(facts_search_body(&json!({"query":"q"})).get("include_archived").is_none());
    }

    #[test]
    fn entity_profile_body_forwards_all_fields_verbatim() {
        let body = super::entity_profile_body(&json!({
            "query": "What does Alice like?", "as_of": "2026-01-01", "scope": "prod",
            "include_archived": true, "max_facts_per_entity": 40,
            "token_budget": 600, "intent_gate": true, "evidence_gap_only": true,
            "exclude_fact_ids": ["f1", "f2"], "exclude_citations": ["0123456789abcdef01234567"],
            "min_relevance": 1.5
        }));
        assert_eq!(body["query"], json!("What does Alice like?"));
        assert_eq!(body["as_of"], json!("2026-01-01"));
        assert_eq!(body["scope"], json!("prod"));
        assert_eq!(body["include_archived"], json!(true));
        assert_eq!(body["max_facts_per_entity"], json!(40));
        assert_eq!(body["token_budget"], json!(600));
        assert_eq!(body["intent_gate"], json!(true));
        assert_eq!(body["evidence_gap_only"], json!(true));
        assert_eq!(body["exclude_fact_ids"], json!(["f1", "f2"]));
        assert_eq!(body["exclude_citations"], json!(["0123456789abcdef01234567"]));
        assert_eq!(body["min_relevance"], json!(1.5));
        // Bare query: nothing invented — absent options stay absent so the
        // service sees the exact legacy request shape for legacy callers.
        let bare = super::entity_profile_body(&json!({"query": "q"}));
        assert_eq!(bare, json!({"query": "q"}));
    }

    #[test]
    fn entity_profile_body_forwards_malformed_verbatim_and_strips_credentials() {
        // I3: malformed inputs are forwarded EXACTLY so REST validation
        // rejects them — silently dropping `-1` or `"0"` would degrade the
        // caller into an unbudgeted profile without any error.
        let body = super::entity_profile_body(&json!({
            "query": "q", "token_budget": -1, "min_relevance": "bad",
            "exclude_fact_ids": "f1", "key": "smuggled-key", "project": "smuggled-project"
        }));
        assert_eq!(body["token_budget"], json!(-1), "malformed budget forwarded verbatim");
        assert_eq!(body["min_relevance"], json!("bad"), "non-numeric relevance forwarded verbatim");
        assert_eq!(body["exclude_fact_ids"], json!("f1"), "scalar exclusion forwarded verbatim");
        assert!(body.get("key").is_none(), "credential smuggling impossible");
        assert!(body.get("project").is_none(), "project smuggling impossible");
    }

    #[test]
    fn citation_url_encodes_token() {
        let url = citation_url("http://x", "abc?active_project=evil#frag", &json!({}));
        assert!(!url.contains('?'), "smuggled query separator encoded: {url}");
        assert!(!url.contains('#'), "fragment separator encoded: {url}");
        let plain = citation_url("http://x", "0123456789abcdef01234567", &json!({}));
        assert!(plain.ends_with("/v1/citations/0123456789abcdef01234567"), "hex tokens unchanged: {plain}");
    }

    #[test]
    fn citation_url_encodes_active_project() {
        let url = citation_url("http://x", "tok", &json!({"active_project": "project-b"}));
        assert!(url.contains("active_project=project-b"), "{url}");
        // injection resistance: a crafted value cannot smuggle extra params
        let evil = citation_url("http://x", "tok", &json!({"active_project": "a&key=secret"}));
        assert!(evil.contains("a%26key%3Dsecret"), "{evil}");
        assert!(!evil.contains("&key="), "{evil}");
    }
}
