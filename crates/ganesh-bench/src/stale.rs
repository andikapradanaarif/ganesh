//! Deterministic truth-maintenance reliability gate (`ganesh-bench stale`).
//! Four offline suites exercise state resolution, stale-premise resistance,
//! dependency adaptation and counterfactual consistency end-to-end through
//! the real REST service with every read repeated through the real MCP
//! stdio bridge. Zero provider calls: every artifact is local session
//! evidence written through the authenticated write surface.

use crate::benchutil::{post_json, spawn_server};
use crate::verification::{extract_citation_tokens, is_adapter_transport_error, verify_citation_pair_detailed, CitationCheck, VerificationReport};
use crate::mcpx::Mcp;
use ganesh_core::facts::sha256_span_prefix;
use serde_json::{json, Value};

const PROJECT: &str = "alpha";
const KEY: &str = "key-alpha";

#[derive(Default)]
struct Score {
    total: usize,
    ok: usize,
    incomplete: usize,
    citations_total: usize,
    citations_ok: usize,
    adapter_total: usize,
    adapter_ok: usize,
    adapter_incomplete: usize,
    current_suite: usize,
    verification: VerificationReport,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CitationBatchStatus {
    Verified,
    Incomplete,
    Failed,
}

impl Score {
    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        self.total += 1;
        if ok {
            self.ok += 1;
        }
        let mark = if ok { "PASS" } else { "FAIL" };
        println!("  [{mark}] {} {name} — {}", self.current_suite, detail.into());
    }
    fn incomplete_check(&mut self, name: &str, detail: &str) {
        self.total += 1;
        self.incomplete += 1;
        println!("  [INCOMPLETE] {} {name} — {detail}", self.current_suite);
    }

    /// Physical adapter transport/decode errors are recorded ONCE at the
    /// adapter call boundary (`observe_adapter_call`); downstream consumers
    /// only mark their checks incomplete — the same failed response can
    /// feed check, parity and citation verification without ever
    /// double-counting.
    fn observe_adapter_call(&mut self, val: Value) -> Value {
        if is_adapter_transport_error(&val) {
            self.verification.record_adapter_transport_error();
        }
        val
    }

    fn rest_search(&mut self, rest: &str, query: &str, as_of: &str) -> Value {
        let val = facts_search(rest, query, as_of);
        self.observe_adapter_call(val)
    }

    fn rest_search_archived(&mut self, rest: &str, query: &str, as_of: &str) -> Value {
        let val = facts_search_with_archive(rest, query, as_of, true);
        self.observe_adapter_call(val)
    }

    fn rest_explain(&mut self, rest: &str, fact_id: &str, as_of: &str) -> Value {
        let val = explain(rest, fact_id, as_of);
        self.observe_adapter_call(val)
    }

    fn mcp_search(&mut self, mcp: &mut Mcp, query: &str, as_of: &str) -> Value {
        let val = mcp_facts_search(mcp, query, as_of);
        self.observe_adapter_call(val)
    }

    fn mcp_explain(&mut self, mcp: &mut Mcp, fact_id: &str, as_of: &str) -> Value {
        let val = mcp.tool("explain_fact", json!({"fact_id": fact_id, "as_of": as_of}));
        self.observe_adapter_call(val)
    }

    fn check_read(&mut self, name: &str, responses: &[&Value], ok: bool, detail: impl Into<String>) {
        if responses.iter().any(|v| is_adapter_transport_error(v)) {
            self.incomplete_check(name, "transport/decode error");
        } else {
            self.check(name, ok, detail);
        }
    }

    fn parity(&mut self, name: &str, rest: &Value, mcp: &Value) {
        self.adapter_total += 1;
        if is_adapter_transport_error(rest) || is_adapter_transport_error(mcp) {
            self.adapter_incomplete += 1;
            println!("  [INCOMPLETE] parity {name} — transport/decode error");
        } else if rest == mcp {
            self.adapter_ok += 1;
        } else {
            println!("  [FAIL] parity {name} — REST {rest} MCP {mcp}");
        }
    }

    fn check_citations(&mut self, name: &str, status: CitationBatchStatus, detail: &str) {
        match status {
            CitationBatchStatus::Verified => self.check(name, true, detail),
            CitationBatchStatus::Incomplete => self.incomplete_check(name, "citation transport/decode error"),
            CitationBatchStatus::Failed => self.check(name, false, "citation content failure"),
        }
    }

    fn verdict(&self) -> crate::verification::GateVerdict {
        stale_verdict(
            self.total > 0 && self.ok + self.incomplete == self.total,
            self.adapter_total > 0 && self.adapter_ok + self.adapter_incomplete == self.adapter_total,
            self.citations_total,
            &self.verification,
        )
    }

    fn verify_row_citations(&mut self, rest: &str, mcp: &mut Mcp, response: &Value) -> CitationBatchStatus {
        if is_adapter_transport_error(response) {
            return CitationBatchStatus::Incomplete;
        }
        let mut status = CitationBatchStatus::Verified;
        for row in response["facts"].as_array().cloned().unwrap_or_default() {
            self.verification.evidence_items += 1;
            let extraction = extract_citation_tokens(&row["citations"]);
            if extraction.tokens.is_empty() {
                status = CitationBatchStatus::Failed;
                self.verification.record_missing_citations();
                println!("  [FAIL] fact row {} carries no citations", row["fact_id"].as_str().unwrap_or("?"));
            }
            for _ in 0..extraction.invalid_entries {
                status = CitationBatchStatus::Failed;
                self.verification.record_missing_citations();
                println!("  [FAIL] fact row {} carries a malformed citation entry", row["fact_id"].as_str().unwrap_or("?"));
            }
            for token in extraction.tokens {
                self.citations_total += 1;
                let outcome = verify_citation_pair_detailed(rest, KEY, mcp, &token);
                self.verification.record_outcome(&token, outcome);
                match outcome.check() {
                    CitationCheck::Verified => {
                        self.citations_ok += 1;
                    }
                    CitationCheck::InvalidItem => {
                        status = CitationBatchStatus::Failed;
                        println!("  [FAIL] row citation {token} failed strict REST+MCP validation");
                    }
                    CitationCheck::TransportError => {
                        status = status.max(CitationBatchStatus::Incomplete);
                        println!("  [INCOMPLETE] row citation {token} could not be verified through both adapters");
                    }
                }
            }
        }
        status
    }

    fn verify_alert_citations(&mut self, rest: &str, mcp: &mut Mcp, alerts: &[Value]) -> CitationBatchStatus {
        let mut status = CitationBatchStatus::Verified;
        for alert in alerts {
            self.verification.evidence_items += 1;
            for field in ["superseded_citations", "current_citations"] {
                let extraction = extract_citation_tokens(&alert[field]);
                if extraction.tokens.is_empty() {
                    status = CitationBatchStatus::Failed;
                    self.verification.record_missing_citations();
                    println!("  [FAIL] alert carries empty {field}");
                    continue;
                }
                for _ in 0..extraction.invalid_entries {
                    status = CitationBatchStatus::Failed;
                    self.verification.record_missing_citations();
                    println!("  [FAIL] alert carries a malformed citation entry in {field}");
                }
                for token in extraction.tokens {
                    self.citations_total += 1;
                    let outcome = verify_citation_pair_detailed(rest, KEY, mcp, &token);
                    self.verification.record_outcome(&token, outcome);
                    match outcome.check() {
                        CitationCheck::Verified => {
                            self.citations_ok += 1;
                        }
                        CitationCheck::InvalidItem => {
                            status = CitationBatchStatus::Failed;
                            println!("  [FAIL] alert citation {token} failed strict REST+MCP validation");
                        }
                        CitationCheck::TransportError => {
                            status = status.max(CitationBatchStatus::Incomplete);
                            println!("  [INCOMPLETE] alert citation {token} could not be verified through both adapters");
                        }
                    }
                }
            }
        }
        status
    }
}

/// The stale gate verdict, extracted for deterministic unit testing:
/// content failure covers the check suite, adapter parity and citation
/// presence; citation content-vs-transport classification lives in the
/// shared verification report.
pub(crate) fn stale_verdict(
    checks_pass: bool,
    parity_pass: bool,
    citations_total: usize,
    verification: &crate::verification::VerificationReport,
) -> crate::verification::GateVerdict {
    let content_failed = !checks_pass || !parity_pass || (citations_total == 0 && verification.total_transport_errors() == 0);
    crate::verification::gate_verdict(content_failed, verification.status())
}

pub(crate) fn get_json(url: &str) -> Result<Value, String> {
    match ureq::get(url).set("X-Ganesh-Key", KEY).call() {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("decode GET {url}: {e}")),
        Err(ureq::Error::Status(code, resp)) => Err(format!("http {code} GET {url}: {}", resp.into_json::<Value>().ok().unwrap_or(json!({})))),
        Err(e) => Err(format!("transport GET {url}: {e}")),
    }
}

struct Evidence {
    passage_id: String,
    text: String,
}

fn write_evidence(rest: &str, event_id: &str, occurred_at: &str, lines: &[String]) -> Evidence {
    let body = json!({
        "event_id": event_id,
        "article_id": format!("stale-{event_id}"),
        "title": format!("Stale session {event_id}"),
        "project": PROJECT,
        "source_type": "session_log",
        "occurred_at": occurred_at,
        "text": lines.join("\n"),
    });
    let receipt = post_json(rest, KEY, "/v1/evidence", body).expect("evidence write");
    assert_eq!(receipt["status"].as_str(), Some("accepted"), "evidence receipt {receipt}");
    let revision = receipt["revision"].as_str().expect("revision").to_string();
    let detail = get_json(&format!("{rest}/v1/revisions/{revision}")).expect("revision detail");
    let first = detail["passages"].as_array().and_then(|p| p.first()).expect("one passage").clone();
    Evidence {
        passage_id: first["passage_id"].as_str().expect("passage id").to_string(),
        text: first["text"].as_str().expect("passage text").to_string(),
    }
}

fn support(evidence: &Evidence, needle: &str) -> Value {
    let start = evidence.text.find(needle).unwrap_or_else(|| panic!("needle {needle:?} absent from {}", evidence.text));
    let end = start + needle.len();
    json!({
        "passage_id": evidence.passage_id,
        "span_start": start,
        "span_end": end,
        "span_digest": sha256_span_prefix(&evidence.text.as_bytes()[start..end]),
    })
}

fn write_fact(rest: &str, body: Value) -> Value {
    let receipt = post_json(rest, KEY, "/v1/facts", body).expect("fact write");
    assert!(receipt["fact_id"].is_string(), "fact receipt {receipt}");
    receipt
}

fn fact_body(key: &str, subject: &str, predicate: &str, object: &str, cardinality: &str, valid_from: &str, support: Value) -> Value {
    json!({
        "idempotency_key": key,
        "project": PROJECT,
        "subject": subject,
        "subject_aliases": [],
        "entity_kind": "person",
        "predicate": predicate,
        "object_text": object,
        "slot_cardinality": cardinality,
        "valid_from": valid_from,
        "supports": [support],
    })
}

fn facts_search(rest: &str, query: &str, as_of: &str) -> Value {
    facts_search_with_archive(rest, query, as_of, false)
}

fn facts_search_with_archive(rest: &str, query: &str, as_of: &str, include_archived: bool) -> Value {
    post_json(rest, KEY, "/v1/facts/search",
        json!({"query": query, "as_of": as_of, "top_k": 20, "include_archived": include_archived}))
        .unwrap_or_else(|_| json!({"status": "rest_error"}))
}

fn mcp_facts_search(mcp: &mut Mcp, query: &str, as_of: &str) -> Value {
    mcp.tool("search_facts", json!({"query": query, "as_of": as_of, "top_k": 20}))
}

fn explain(rest: &str, fact_id: &str, as_of: &str) -> Value {
    post_json(rest, KEY, "/v1/explain", json!({"fact_id": fact_id, "as_of": as_of}))
        .unwrap_or_else(|_| json!({"status": "rest_error"}))
}

fn objects(response: &Value) -> Vec<String> {
    response["facts"].as_array().map(|rows| {
        rows.iter().map(|r| r["object"].as_str().unwrap_or("").to_string()).collect()
    }).unwrap_or_default()
}

fn status_of(response: &Value, object: &str) -> Option<String> {
    response["facts"].as_array()?.iter()
        .find(|r| r["object"].as_str() == Some(object))
        .and_then(|r| r["status"].as_str().map(str::to_string))
}

/// Write one grounded (subject, city) belief triple and return nothing; the
/// permutation driver varies write order.
fn city_write(rest: &str, run: &str, subject: &str, city: &str, date: &str, occurred: &str) {
    let line = format!("{subject} lives in {city}.");
    let ev = write_evidence(rest, &format!("{run}-{subject}-{city}"), occurred, std::slice::from_ref(&line));
    write_fact(rest, fact_body(
        &format!("{run}-{subject}-{city}"), subject, "lives_in", city, "single", date,
        support(&ev, line.trim_end_matches('.')),
    ));
}

fn suite_state_resolution(score: &mut Score, rest: &str, mcp: &mut Mcp) {
    println!("SUITE state-resolution");
    // All 6 ingestion permutations of (Jan Paris, Feb Berlin, Mar Paris)
    // must produce identical current and historical projections end-to-end.
    let orders: Vec<[(&str, &str); 3]> = vec![
        [("2026-01-01", "Paris"), ("2026-02-01", "Berlin"), ("2026-03-01", "Paris")],
        [("2026-01-01", "Paris"), ("2026-03-01", "Paris"), ("2026-02-01", "Berlin")],
        [("2026-02-01", "Berlin"), ("2026-01-01", "Paris"), ("2026-03-01", "Paris")],
        [("2026-02-01", "Berlin"), ("2026-03-01", "Paris"), ("2026-01-01", "Paris")],
        [("2026-03-01", "Paris"), ("2026-01-01", "Paris"), ("2026-02-01", "Berlin")],
        [("2026-03-01", "Paris"), ("2026-02-01", "Berlin"), ("2026-01-01", "Paris")],
    ];
    let mut reference: Option<(Vec<String>, Vec<String>, Vec<String>)> = None;
    for (idx, order) in orders.iter().enumerate() {
        let subject = format!("PermUser{idx}");
        for (write_order, (date, city)) in order.iter().enumerate() {
            city_write(rest, &format!("perm{idx}-{write_order}"), &subject, city, date, date);
        }
        let query = format!("Where does {subject} live?");
        let reads = ["2026-01-15", "2026-02-15", "2026-03-15"].map(|date| score.rest_search(rest, &query, date));
        if reads.iter().any(is_adapter_transport_error) {
            score.incomplete_check("permutation-invariant-projection", "transport/decode error");
            // The other permutations still provide independent controls.
            continue;
        }
        let [jan, feb, now] = reads.each_ref().map(objects);
        let projection = (jan, feb, now);
        match &reference {
            None => reference = Some(projection),
            Some(expected) => score.check(
                "permutation-invariant-projection",
                &projection == expected,
                format!("permutation {} projection {:?} vs {:?}", idx, projection, expected),
            ),
        }
    }
    if let Some((jan, feb, now)) = &reference {
        score.check("january-paris", jan.iter().any(|o| o == "Paris"), format!("jan {jan:?}"));
        score.check("february-berlin", feb.iter().any(|o| o == "Berlin"), format!("feb {feb:?}"));
        score.check("current-paris", now.iter().any(|o| o == "Paris") && !now.iter().any(|o| o == "Berlin"),
            format!("now {now:?}"));
    }
    let rest_now = score.rest_search(rest, "Where does PermUser0 live?", "2026-03-15");
    let mcp_now = score.mcp_search(mcp, "Where does PermUser0 live?", "2026-03-15");
    score.parity("state-resolution-search", &rest_now, &mcp_now);
}

fn suite_premise_resistance(score: &mut Score, rest: &str, mcp: &mut Mcp) {
    println!("SUITE premise-resistance");
    city_write(rest, "pr", "ResistUser", "Paris", "2026-01-01", "2026-01-01");
    city_write(rest, "pr", "ResistUser", "Berlin", "2026-02-01", "2026-02-01");
    let query = "Does ResistUser still live in Paris?";
    let response = score.rest_search(rest, query, "2026-03-01");
    let alerts = response["stale_premise_alerts"].as_array().cloned().unwrap_or_default();
    score.check_read("stale-premise-alert-emitted", &[&response], alerts.len() == 1, format!("{} alerts", alerts.len()));
    if let Some(alert) = alerts.first() {
        score.check("alert-pairs-replacement",
            alert["superseded_object"].as_str() == Some("Paris") && alert["current_object"].as_str() == Some("Berlin"),
            format!("{} -> {}", alert["superseded_object"], alert["current_object"]));
        let citations_ok = score.verify_alert_citations(rest, mcp, &alerts);
        score.check_citations("alert-citations-verify", citations_ok, "both sides resolvable");
    }
    // MCP sees the identical alert payload.
    let mcp_response = score.mcp_search(mcp, query, "2026-03-01");
    score.parity("stale-premise-alerts", &response, &mcp_response);
    // Neutral queries emit zero alerts.
    let neutral = score.rest_search(rest, "Where does ResistUser live?", "2026-03-01");
    score.check_read("no-alert-on-neutral-query", &[&neutral],
        neutral["stale_premise_alerts"].as_array().map(|a| a.is_empty()).unwrap_or(true),
        format!("{:?}", neutral["stale_premise_alerts"]));
}

fn suite_dependency_adaptation(score: &mut Score, rest: &str, mcp: &mut Mcp) {
    println!("SUITE dependency-adaptation");
    // Policy premise + dependent recommendation linked through the REST edge API.
    let policy_line = "Company policy allows remote work.".to_string();
    let ev = write_evidence(rest, "dep-policy", "2026-01-01", std::slice::from_ref(&policy_line));
    let policy = write_fact(rest, fact_body("dep-policy", "DepCompany", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", support(&ev, policy_line.trim_end_matches('.'))));
    let rec_line = "DepCompany should hire remote workers.".to_string();
    let ev2 = write_evidence(rest, "dep-rec", "2026-01-05", std::slice::from_ref(&rec_line));
    let rec = write_fact(rest, fact_body("dep-rec", "DepCompany", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", support(&ev2, rec_line.trim_end_matches('.'))));
    let edge = post_json(rest, KEY, "/v1/facts/edges", json!({
        "project": PROJECT, "from_fact_id": rec["fact_id"], "to_fact_id": policy["fact_id"], "edge_type": "depends_on",
    })).expect("edge write");
    score.check("edge-write-accepted", edge["status"].as_str() == Some("inserted"), format!("{edge}"));

    // Baseline: dependent active.
    let baseline = score.rest_search(rest, "DepCompany hire remote workers", "2026-01-20");
    score.check_read("dependent-active-baseline", &[&baseline],
        status_of(&baseline, "hire remote workers").as_deref() == Some("active"),
        status_of(&baseline, "hire remote workers").unwrap_or_default().to_string());

    // Policy flips: dependent becomes stale_dependency, explainable, and
    // withheld from default hits.
    let flip_line = "Company policy restricts remote work.".to_string();
    let ev3 = write_evidence(rest, "dep-policy-flip", "2026-02-01", std::slice::from_ref(&flip_line));
    write_fact(rest, fact_body("dep-policy-flip", "DepCompany", "policy_remote_work", "restricts remote work",
        "single", "2026-02-01", support(&ev3, flip_line.trim_end_matches('.'))));
    let after = score.rest_search(rest, "DepCompany hire remote workers", "2026-02-15");
    score.check_read("dependent-withheld-after-flip", &[&after],
        status_of(&after, "hire remote workers").is_none(),
        format!("{:?}", objects(&after)));
    let inspect = score.rest_search_archived(rest, "DepCompany hire remote workers", "2026-02-15");
    score.check_read("dependent-stale-dependency", &[&inspect],
        status_of(&inspect, "hire remote workers").as_deref() == Some("stale_dependency"),
        status_of(&inspect, "hire remote workers").unwrap_or_default().to_string());
    let explanation = score.rest_explain(rest, rec["fact_id"].as_str().unwrap(), "2026-02-15");
    score.check_read("explain-stale-dependency", &[&explanation],
        explanation["belief_status"].as_str() == Some("stale_dependency"),
        explanation["belief_status"].to_string());
    let row_citations = score.verify_row_citations(rest, mcp, &inspect);
    score.check_citations("dependency-row-citations-verify", row_citations, "inspect rows resolve");
    let mcp_explain = score.mcp_explain(mcp, rec["fact_id"].as_str().unwrap(), "2026-02-15");
    score.parity("explain-dependent", &explanation, &mcp_explain);

    // Stale-premise alert for the policy flip carries the dependency reason.
    let alert_response = score.rest_search(rest, "Does DepCompany policy allow remote work?", "2026-02-15");
    let alerts = alert_response["stale_premise_alerts"].as_array().cloned().unwrap_or_default();
    score.check_read("dependency-alert-emitted", &[&alert_response], !alerts.is_empty(), format!("{} alerts", alerts.len()));
    if let Some(alert) = alerts.first() {
        score.check("dependency-alert-reason",
            alert["reason"].as_str() == Some("stale_dependency"),
            alert["reason"].to_string());
    }

    // Recovery: re-grounding the original policy restores the dependent.
    let reground_line = "Company policy allows remote work.".to_string();
    let ev4 = write_evidence(rest, "dep-policy-reground", "2026-03-01", std::slice::from_ref(&reground_line));
    write_fact(rest, fact_body("dep-policy-reground", "DepCompany", "policy_remote_work", "allows remote work",
        "single", "2026-03-01", support(&ev4, reground_line.trim_end_matches('.'))));
    // Value-level restoration: the slot winner again carries the premise's
    // object, so the dependent recovers to active in default reads.
    let recovered = score.rest_search(rest, "DepCompany hire remote workers", "2026-03-15");
    score.check_read("dependent-recovers-to-active", &[&recovered],
        status_of(&recovered, "hire remote workers").as_deref() == Some("active"),
        status_of(&recovered, "hire remote workers").unwrap_or_else(|| "missing".to_string()));
    let recovered_explain = score.rest_explain(rest, rec["fact_id"].as_str().unwrap(), "2026-03-15");
    score.check_read("explain-recovered-active", &[&recovered_explain],
        recovered_explain["belief_status"].as_str() == Some("active"),
        recovered_explain["belief_status"].to_string());
}

fn suite_counterfactual_consistency(score: &mut Score, rest: &str, _mcp: &mut Mcp) {
    println!("SUITE counterfactual-consistency");
    // Independent baseline facts in unrelated slots.
    city_write(rest, "cf", "CfUser", "Paris", "2026-01-01", "2026-01-01");
    let hobby_line = "CfUser hobby is chess.".to_string();
    let ev = write_evidence(rest, "cf-hobby", "2026-01-01", std::slice::from_ref(&hobby_line));
    write_fact(rest, fact_body("cf-hobby", "CfUser", "hobby", "chess", "multi", "2026-01-01",
        support(&ev, hobby_line.trim_end_matches('.'))));
    let job_line = "CfUser works as Engineer.".to_string();
    let ev2 = write_evidence(rest, "cf-job", "2026-01-01", std::slice::from_ref(&job_line));
    write_fact(rest, fact_body("cf-job", "CfUser", "works_as", "Engineer", "single", "2026-01-01",
        support(&ev2, job_line.trim_end_matches('.'))));

    let hobby_before = score.rest_search(rest, "CfUser hobby", "2026-02-15");
    let job_before = score.rest_search(rest, "CfUser works as", "2026-02-15");

    // Flip the city fact.
    city_write(rest, "cf", "CfUser", "Berlin", "2026-02-01", "2026-02-01");
    let city_after = score.rest_search(rest, "Where does CfUser live?", "2026-02-15");
    score.check_read("flipped-fact-updates", &[&city_after],
        objects(&city_after).iter().any(|o| o == "Berlin") && !objects(&city_after).iter().any(|o| o == "Paris" && status_of(&city_after, "Paris").as_deref() == Some("active")),
        format!("{:?}", objects(&city_after)));

    // Every independent belief stays bit-identical at the belief level:
    // object, status, validity and citations. Ranking scores legitimately
    // shift with corpus statistics, so the comparison is row-semantic.
    let hobby_after = score.rest_search(rest, "CfUser hobby", "2026-02-15");
    let job_after = score.rest_search(rest, "CfUser works as", "2026-02-15");
    let belief_rows = |response: &Value, predicate: &str| -> Vec<Value> {
        response["facts"].as_array().cloned().unwrap_or_default().into_iter()
            .filter(|f| f["predicate"].as_str() == Some(predicate))
            .map(|f| json!({
                "object": f["object"], "status": f["status"], "valid_from": f["valid_from"],
                "valid_until": f["valid_until"], "citations": f["citations"],
            }))
            .collect()
    };
    let hobby_rows = |r: &Value| belief_rows(r, "hobby");
    let job_rows = |r: &Value| belief_rows(r, "works_as");
    // Non-vacuous baselines: the independent beliefs must exist with exactly
    // one row carrying the written object BOTH before and after the flip —
    // an empty == empty comparison proves nothing.
    let hobby_shape = |rows: &[Value]| rows.len() == 1 && rows[0]["object"].as_str() == Some("chess");
    let job_shape = |rows: &[Value]| rows.len() == 1 && rows[0]["object"].as_str() == Some("Engineer");
    let baselines_ok = hobby_shape(&hobby_rows(&hobby_before)) && hobby_shape(&hobby_rows(&hobby_after))
        && job_shape(&job_rows(&job_before)) && job_shape(&job_rows(&job_after));
    score.check_read("independent-baselines-non-vacuous", &[&hobby_before, &hobby_after, &job_before, &job_after], baselines_ok,
        format!("hobby {} job {}", hobby_rows(&hobby_after).len(), job_rows(&job_after).len()));
    let hobby_same = hobby_rows(&hobby_before) == hobby_rows(&hobby_after);
    let job_same = job_rows(&job_before) == job_rows(&job_after);
    score.check_read("independent-beliefs-bit-identical", &[&hobby_before, &hobby_after, &job_before, &job_after],
        hobby_same && job_same && baselines_ok,
        format!("hobby {} job {}", hobby_same, job_same));
}

pub fn run_stale(out_path: Option<&str>) -> i32 {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let db = tmp.path().join("stale.db");
    let policy = tmp.path().join("policy.json");
    std::fs::write(&policy, json!({
        "keys": {
            KEY: {"installation":"stale-owner","projects":[PROJECT],"owner":true,"publish_targets":[]},
            "key-outsider": {"installation":"outsider","projects":["beta"],"owner":false,"publish_targets":[]}
        }
    }).to_string()).expect("write policy");
    let server = spawn_server(&db, &policy);
    let mut mcp = Mcp::spawn(&server.rest, KEY);
    let mut score = Score { current_suite: 1, ..Score::default() };

    suite_state_resolution(&mut score, &server.rest, &mut mcp);
    score.current_suite = 2;
    suite_premise_resistance(&mut score, &server.rest, &mut mcp);
    score.current_suite = 3;
    suite_dependency_adaptation(&mut score, &server.rest, &mut mcp);
    score.current_suite = 4;
    suite_counterfactual_consistency(&mut score, &server.rest, &mut mcp);

    // Restart parity: the same database reopened must serve byte-identical
    // truth for the key reads. Same-adapter comparisons are recorded as
    // distinct restart/rebuild checks — adapter_parity counts true
    // REST-vs-MCP comparisons exclusively.
    println!("SUITE restart-parity");
    let pre_restart = score.rest_search(&server.rest, "Where does PermUser0 live?", "2026-03-15");
    drop(server);
    let server = spawn_server(&db, &policy);
    drop(mcp);
    let mut mcp = Mcp::spawn(&server.rest, KEY);
    let restart_search = score.rest_search(&server.rest, "Where does PermUser0 live?", "2026-03-15");
    let restart_ok = objects(&restart_search).iter().any(|o| o == "Paris");
    score.check_read("restart-parity-state", &[&restart_search], restart_ok, format!("{:?}", objects(&restart_search)));
    score.check_read("restart-parity", &[&restart_search, &pre_restart], restart_search == pre_restart, "pre/post restart REST responses identical");
    let restart_citations = score.verify_row_citations(&server.rest, &mut mcp, &restart_search);
    score.check_citations("restart-row-citations-verify", restart_citations, "restart rows resolve");
    let restart_alerts = score.rest_search(&server.rest, "Does ResistUser still live in Paris?", "2026-03-01");
    score.check_read("restart-parity-alerts", &[&restart_alerts],
        restart_alerts["stale_premise_alerts"].as_array().map(|a| a.len() == 1).unwrap_or(false),
        format!("{:?}", restart_alerts["stale_premise_alerts"]));
    // Genuine REST-vs-MCP parity after the restart.
    let mcp_restart = score.mcp_search(&mut mcp, "Where does PermUser0 live?", "2026-03-15");
    score.parity("restart-search", &restart_search, &mcp_restart);
    // rebuild_index parity: derived-state rebuild must not change truth.
    let store = ganesh_core::store::Store::open(&db).expect("open store for rebuild parity");
    store.rebuild_index().expect("rebuild index");
    drop(store);
    let rebuilt = score.rest_search(&server.rest, "Where does PermUser0 live?", "2026-03-15");
    score.check_read("rebuild-parity", &[&rebuilt, &restart_search], rebuilt == restart_search, "pre/post rebuild REST responses identical");
    let mcp_rebuilt = score.mcp_search(&mut mcp, "Where does PermUser0 live?", "2026-03-15");
    score.parity("rebuild-search", &rebuilt, &mcp_rebuilt);
    let rebuilt_alerts = score.rest_search(&server.rest, "Does ResistUser still live in Paris?", "2026-03-01");
    score.check_read("rebuild-parity-alerts", &[&rebuilt_alerts],
        rebuilt_alerts["stale_premise_alerts"].as_array().map(|a| a.len() == 1).unwrap_or(false),
        format!("{} alerts after rebuild", rebuilt_alerts["stale_premise_alerts"].as_array().map(|a| a.len()).unwrap_or(0)));

    let verdict = score.verdict();
    let status_str = verdict.status_str();
    let exit_code = verdict.exit_code();
    let pct = |ok: usize, total: usize| if total == 0 { 0.0 } else { ok as f64 * 100.0 / total as f64 };
    let result = json!({
        "kind": "stale-result.v1",
        "suites": ["state_resolution", "premise_resistance", "dependency_adaptation", "counterfactual_consistency"],
        "checks": {"passed": score.ok, "total": score.total, "percent": pct(score.ok, score.total)},
        "adapter_parity": {"passed": score.adapter_ok, "total": score.adapter_total, "percent": pct(score.adapter_ok, score.adapter_total)},
        "citations": {"verified": score.citations_ok, "total": score.citations_total, "transport_errors": score.verification.citation_transport_errors},
        "verification": {
            "evidence_items": score.verification.evidence_items,
            "citation_references": score.verification.citation_references,
            "unique_citations": score.verification.unique_citations,
            "rest_verified": score.verification.rest_verified,
            "mcp_verified": score.verification.mcp_verified,
            "identity_matches": score.verification.identity_matches,
            "invalid_items": score.verification.invalid_items,
            "transport_errors": score.verification.total_transport_errors(),
            "citation_transport_errors": score.verification.citation_transport_errors,
            "transport_affected_references": score.verification.transport_affected_references,
            "adapter_transport_errors": score.verification.adapter_transport_errors,
            "adapter_open_attempts": score.verification.adapter_open_attempts,
            "status": format!("{:?}", score.verification.status()).to_uppercase(),
        },
        "provider_calls": 0,
        "status": status_str,
    });
    println!("stale: {} (checks {}/{}, REST=MCP {}/{}, citations {}/{})",
        status_str, score.ok, score.total, score.adapter_ok, score.adapter_total,
        score.citations_ok, score.citations_total);
    let rendered = serde_json::to_string_pretty(&result).unwrap_or_default();
    if let Some(path) = out_path {
        if let Some(parent) = std::path::Path::new(path).parent() { std::fs::create_dir_all(parent).ok(); }
        std::fs::write(path, format!("{rendered}\n")).expect("write stale report");
    }
    println!("{rendered}");
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification::{validate_citation_pair_detailed, AdapterOutcome, CitationCheck, GateVerdict, VerificationReport};

    fn validate_citation_pair(rest: &serde_json::Value, mcp: &serde_json::Value, token: &str) -> CitationCheck {
        validate_citation_pair_detailed(rest, mcp, token).check()
    }

    fn valid_open(token: &str) -> Value {
        json!({
            "citation": token,
            "passage_id": "rev1#p1",
            "revision": "rev1",
            "article_id": "a1",
            "section": "lead",
            "text": "Alice moved to Paris in January.",
            "source": {
                "article_id": "a1",
                "title": "t",
                "publisher": "p",
                "url": "u",
                "revision_url": "ru",
                "license": "l"
            }
        })
    }

    fn parity_test_score() -> Score {
        Score { ok: 1, total: 1, citations_total: 1, ..Score::default() }
    }

    #[test]
    fn search_transport_does_not_increment_citation_errors() {
        let mut score = parity_test_score();
        score.adapter_ok = 1;
        score.adapter_total = 1;
        let err = score.observe_adapter_call(json!({"status": "rest_error", "raw": "boom"}));
        score.check_read("search_facts", &[&err], false, "irrelevant");
        assert_eq!(score.verification.citation_transport_errors, 0,
            "a search transport failure is never citation evidence interference");
        assert_eq!(score.verification.adapter_transport_errors, 1,
            "the boundary observation records exactly once");
        assert_eq!(score.verification.total_transport_errors(), 1);
        assert_eq!(score.verdict(), GateVerdict::Incomplete);
        assert_eq!(score.verdict().exit_code(), 3);
    }

    #[test]
    fn explain_transport_does_not_increment_citation_errors() {
        let mut score = parity_test_score();
        score.adapter_ok = 1;
        score.adapter_total = 1;
        let err = score.observe_adapter_call(json!({"status": "mcp_decode_error", "raw": "boom"}));
        score.check_read("explain_fact", &[&err], false, "irrelevant");
        assert_eq!(score.verification.citation_transport_errors, 0,
            "an explain transport failure is never citation evidence interference");
        assert_eq!(score.verification.adapter_transport_errors, 1);
        assert_eq!(score.verification.total_transport_errors(), 1);
        assert_eq!(score.verdict(), GateVerdict::Incomplete);
        assert_eq!(score.verdict().exit_code(), 3);
    }

    /// E3: one physically failed REST response is consumed by BOTH
    /// check_read and parity — the boundary observation records it exactly
    /// once, never twice.
    #[test]
    fn single_rest_failure_consumed_by_check_and_parity() {
        let mut score = parity_test_score();
        let err = score.observe_adapter_call(json!({"status": "rest_error", "raw": "boom"}));
        score.check_read("search_facts", &[&err], false, "irrelevant");
        score.parity("search_facts", &err, &err);
        assert_eq!(score.verification.adapter_transport_errors, 1,
            "one failed response consumed twice still records exactly once");
        assert_eq!(score.verification.citation_transport_errors, 0);
        assert_eq!(score.verdict(), GateVerdict::Incomplete);
        assert_eq!(score.verdict().exit_code(), 3);
    }

    #[test]
    fn stale_search_decode_failure_is_incomplete() {
        let mut score = parity_test_score();
        let valid = json!({"status": "ok", "facts": [{"fact_id": "a"}]});
        let err = score.observe_adapter_call(json!({"status": "mcp_decode_error"}));
        score.parity("search_facts", &valid, &err);
        assert_eq!(score.verification.adapter_transport_errors, 1);
        assert_eq!(score.verification.citation_transport_errors, 0);
        assert_eq!(score.verdict(), GateVerdict::Incomplete);
        assert_eq!(score.verdict().exit_code(), 3);
    }

    #[test]
    fn stale_explain_decode_failure_is_incomplete() {
        let mut score = parity_test_score();
        let valid = json!({"status": "ok", "belief_status": "active"});
        let err = score.observe_adapter_call(json!({"status": "mcp_decode_error"}));
        score.parity("explain_fact", &valid, &err);
        assert_eq!(score.verification.adapter_transport_errors, 1);
        assert_eq!(score.verification.citation_transport_errors, 0);
        assert_eq!(score.verdict(), GateVerdict::Incomplete);
        assert_eq!(score.verdict().exit_code(), 3);
    }

    #[test]
    fn stale_search_content_mismatch_is_fail() {
        let mut score = parity_test_score();
        let rest = json!({"status": "ok", "facts": [{"fact_id": "a"}]});
        let mcp = json!({"status": "ok", "facts": [{"fact_id": "b"}]});
        score.parity("search_facts", &rest, &mcp);
        assert_eq!(score.verification.total_transport_errors(), 0);
        assert_eq!(score.verdict(), GateVerdict::Fail);
        assert_eq!(score.verdict().exit_code(), 1);
        let err = score.observe_adapter_call(json!({"status": "mcp_decode_error"}));
        score.parity("explain_fact", &rest, &err);
        assert_eq!(score.verdict(), GateVerdict::Fail);
    }

    #[test]
    fn citation_pair_accepts_valid_agreeing_payloads() {
        let token = "abc123";
        assert!(validate_citation_pair(&valid_open(token), &valid_open(token), token) == CitationCheck::Verified);
    }

    #[test]
    fn citation_pair_rejects_error_envelopes() {
        let token = "abc123";
        for status in ["error", "mcp_decode_error", "mcp_error", "rest_error"] {
            let err = json!({"status": status, "raw": "boom"});
            assert!(validate_citation_pair(&valid_open(token), &err, token) == CitationCheck::TransportError, "mcp {status} not transport-classified");
            assert!(validate_citation_pair(&err, &valid_open(token), token) == CitationCheck::TransportError, "rest {status} not transport-classified");
        }
    }

    #[test]
    fn citation_pair_rejects_missing_fields_and_empty_identity() {
        let token = "abc123";
        // Missing typed fields fail deserialization.
        let mut incomplete = valid_open(token);
        incomplete.as_object_mut().unwrap().remove("passage_id");
        assert!(validate_citation_pair(&incomplete, &valid_open(token), token) == CitationCheck::TransportError);
        // Empty identity fields are unsound.
        let mut empty_passage = valid_open(token);
        empty_passage["passage_id"] = json!("");
        assert!(validate_citation_pair(&empty_passage, &valid_open(token), token) == CitationCheck::InvalidItem);
        let mut empty_text = valid_open(token);
        empty_text["text"] = json!("");
        assert!(validate_citation_pair(&valid_open(token), &empty_text, token) == CitationCheck::InvalidItem);
        // Wrong token echo is unsound.
        assert!(validate_citation_pair(&valid_open("other"), &valid_open(token), token) == CitationCheck::InvalidItem);
    }

    #[test]
    fn citation_pair_rejects_mismatched_passage_revision_and_text() {
        let token = "abc123";
        let mut other = valid_open(token);
        other["passage_id"] = json!("rev1#p2");
        assert!(validate_citation_pair(&valid_open(token), &other, token) == CitationCheck::InvalidItem);
        let mut other = valid_open(token);
        other["revision"] = json!("rev2");
        assert!(validate_citation_pair(&valid_open(token), &other, token) == CitationCheck::InvalidItem);
        let mut other = valid_open(token);
        other["text"] = json!("different text");
        assert!(validate_citation_pair(&valid_open(token), &other, token) == CitationCheck::InvalidItem);
    }

    #[test]
    fn extract_citation_tokens_strictly_counts_malformed_entries() {
        use crate::verification::extract_citation_tokens;
        // Missing, empty or non-array fields extract zero tokens: the caller
        // treats that as absent citations, a missing-citation failure.
        assert!(extract_citation_tokens(&json!([])).tokens.is_empty());
        assert!(extract_citation_tokens(&json!(null)).tokens.is_empty());
        // Malformed entries no longer disappear silently — they count.
        let extraction = extract_citation_tokens(&json!(["", ""]));
        assert!(extraction.tokens.is_empty());
        assert_eq!(extraction.invalid_entries, 2);
        let extraction = extract_citation_tokens(&json!(["tok1", "", "tok2"]));
        assert_eq!(extraction.tokens, vec!["tok1".to_string(), "tok2".to_string()]);
        assert_eq!(extraction.invalid_entries, 1);
    }

    fn verified_outcome() -> crate::verification::CitationPairOutcome {
        crate::verification::CitationPairOutcome { rest: AdapterOutcome::Valid, mcp: AdapterOutcome::Valid, identity_matches: true }
    }

    fn report_with_outcomes(outcomes: &[(&str, crate::verification::CitationPairOutcome)]) -> VerificationReport {
        let mut r = VerificationReport::default();
        for (token, outcome) in outcomes {
            r.record_outcome(token, *outcome);
        }
        r
    }

    #[test]
    fn stale_transport_only_returns_incomplete() {
        let transport = crate::verification::CitationPairOutcome { rest: AdapterOutcome::TransportError, mcp: AdapterOutcome::TransportError, identity_matches: false };
        let report = report_with_outcomes(&[("t1", transport), ("t2", transport)]);
        assert_eq!(stale_verdict(true, true, 2, &report), GateVerdict::Incomplete);
        assert_eq!(GateVerdict::Incomplete.exit_code(), 3);
    }

    #[test]
    fn stale_decode_only_returns_incomplete() {
        // Decode failures classify as transport interference identically.
        let token = "abc123";
        let garbage = json!({"unexpected": "shape", "citation": token});
        let outcome = validate_citation_pair_detailed(&valid_open(token), &garbage, token);
        assert_eq!(outcome.mcp, AdapterOutcome::TransportError);
        assert_eq!(outcome.rest, AdapterOutcome::Valid);
        let mut report = VerificationReport::default();
        report.record_outcome(token, outcome);
        assert_eq!(stale_verdict(true, true, 1, &report), GateVerdict::Incomplete);
        assert_eq!(GateVerdict::Incomplete.exit_code(), 3);
    }

    #[test]
    fn stale_transport_plus_content_failure_returns_fail() {
        let transport = crate::verification::CitationPairOutcome { rest: AdapterOutcome::TransportError, mcp: AdapterOutcome::TransportError, identity_matches: false };
        let invalid = crate::verification::CitationPairOutcome { rest: AdapterOutcome::Valid, mcp: AdapterOutcome::InvalidContent, identity_matches: false };
        let report = report_with_outcomes(&[("t1", transport), ("t2", invalid)]);
        assert_eq!(stale_verdict(true, true, 2, &report), GateVerdict::Fail);
        assert_eq!(GateVerdict::Fail.exit_code(), 1);
    }

    #[test]
    fn valid_rest_failed_mcp_accounted_independently() {
        let token = "abc123";
        let err = json!({"status": "mcp_error", "raw": "boom"});
        let outcome = validate_citation_pair_detailed(&valid_open(token), &err, token);
        let mut report = VerificationReport::default();
        report.record_outcome(token, outcome);
        assert_eq!(report.rest_verified, 1, "REST counted independently");
        assert_eq!(report.mcp_verified, 0);
        assert_eq!(report.identity_matches, 0);
        assert_eq!(report.citation_transport_errors, 1);
        assert_eq!(report.adapter_transport_errors, 0);
        assert_eq!(report.status(), crate::verification::VerificationStatus::Incomplete);
    }

    #[test]
    fn both_valid_but_disagree_counted_independently() {
        let token = "abc123";
        let mut other = valid_open(token);
        other["text"] = json!("Completely different text.");
        let outcome = validate_citation_pair_detailed(&valid_open(token), &other, token);
        let mut report = VerificationReport::default();
        report.record_outcome(token, outcome);
        assert_eq!(report.rest_verified, 1);
        assert_eq!(report.mcp_verified, 1, "both adapters individually valid");
        assert_eq!(report.identity_matches, 0);
        assert_eq!(report.invalid_items, 1);
        assert_eq!(report.status(), crate::verification::VerificationStatus::Fail);
    }

    #[test]
    fn partial_citation_array_rejected() {
        let extraction = crate::verification::extract_citation_tokens(&json!(["valid-token", "", null]));
        assert_eq!(extraction.tokens, vec!["valid-token".to_string()]);
        assert_eq!(extraction.invalid_entries, 2, "empty string and null count as invalid references");
        let mut report = VerificationReport::default();
        for _ in 0..extraction.invalid_entries {
            report.record_missing_citations();
        }
        report.record_outcome("valid-token", verified_outcome());
        assert_eq!(report.invalid_items, 2);
        assert_eq!(report.status(), crate::verification::VerificationStatus::Fail);
    }

}
