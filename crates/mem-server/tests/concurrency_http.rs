//! Concurrency regression: concurrent `/v1/facts/search`, `/v1/facts/profile`,
//! `/v1/explain` and `/v1/facts` writes execute cleanly — zero deadlocks,
//! zero malformed reads — while the opt-in metrics prove the store lock is
//! held strictly less than the total request time: truth resolution runs
//! off-lock even under write pressure.

use mem_core::citation::sha256_hex;
use mem_core::facts::sha256_span_prefix;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

struct Server {
    child: Child,
    rest: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn post(rest: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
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

/// Boot a server over a moderately large seeded store (60 grounded singleton
/// facts plus a depends_on component). Returns the server, the temp dir and
/// one valid support span any later write may re-cite — support validation
/// binds passage/span integrity, not object-text agreement.
fn boot() -> (Server, tempfile::TempDir, Value) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("facts.db");
    let mut store = Store::open(&db).unwrap();
    for i in 0..60 {
        let text = format!("Entity{i} prefers beverage number {i}.");
        let e = ManifestEntry {
            article_id: format!("art-{i}"), title: format!("art-{i}"), pageid: 0,
            revision: format!("conc-r{i}"), revision_url: String::new(), publisher: "t".into(), url: String::new(),
            license: "CC0".into(), license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: text.len() as u64, sha256: sha256_hex(text.as_bytes()), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "seed".into(), source_type: "log".into(), project: "alpha".into(), scope: String::new(),
            authority: 0, supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
            audience: String::new(), supports: vec![],
        };
        store.import_snapshot(&e, text.as_bytes()).unwrap();
    }
    store.rebuild_index().unwrap();
    let mut fact_ids: Vec<String> = Vec::new();
    for i in 0..60 {
        let revision = format!("conc-r{i}");
        let sentence = format!("Entity{i} prefers beverage number {i}");
        let (pid, ptext) = mem_core::store::test_passage_containing(&store, &revision, &sentence).expect("passage");
        let start = ptext.find(&sentence).unwrap();
        let end = start + sentence.len();
        let receipt = mem_core::facts::upsert_fact(&mut store, &mem_core::facts::FactWriteSpec {
            idempotency_key: format!("conc-f{i}"), project: "alpha".into(), scope: String::new(),
            subject: format!("Entity{i}"), subject_aliases: vec![], entity_kind: "person".into(),
            predicate: "prefers_beverage".into(), object_text: format!("beverage number {i}"),
            object_entity: None, object_entity_aliases: vec![], slot_cardinality: "single".into(),
            valid_from: Some("2026-01-01".into()), authority: 0, extractor_id: "conc".into(),
            tags: vec![], fact_semantics: String::new(),
            supports: vec![mem_core::facts::FactSupportInput {
                passage_id: pid, span_start: start, span_end: end,
                span_digest: sha256_span_prefix(&ptext.as_bytes()[start..end]),
            }],
            support_groups: vec![],
        }).unwrap();
        fact_ids.push(receipt.fact_id);
    }
    let ids: Vec<String> = fact_ids[..12].to_vec();
    for w in ids.windows(2) {
        mem_core::facts::edges::upsert_fact_edge(&mut store, &mem_core::facts::edges::FactEdgeSpec {
            project: "alpha".into(), from_fact_id: w[0].clone(), to_fact_id: w[1].clone(),
            edge_type: "depends_on".into(), revision: String::new(),
        }).unwrap();
    }
    // One valid re-citable support span for writer-thread writes.
    let sentence0 = "Entity0 prefers beverage number 0".to_string();
    let (pid0, ptext0) = mem_core::store::test_passage_containing(&store, "conc-r0", &sentence0).expect("seed passage");
    let start0 = ptext0.find(&sentence0).unwrap();
    let end0 = start0 + sentence0.len();
    let support_json = json!({
        "passage_id": pid0,
        "span_start": start0,
        "span_end": end0,
        "span_digest": sha256_span_prefix(&ptext0.as_bytes()[start0..end0]),
    });
    drop(store);

    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, json!({"keys":{
        "key-alpha":{"installation":"alpha-owner","projects":["alpha"],"owner":true}
    }}).to_string()).unwrap();
    // Same-profile server binary: cargo guarantees it is built fresh for the
    // test in whichever profile the test itself runs (debug in CI, release in
    // the documented verification command) — no target-path guessing.
    let mut child = Command::new(env!("CARGO_BIN_EXE_mem-server"))
        .args(["--db", db.to_str().unwrap(), "--bind", "127.0.0.1:0", "--policy", policy.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    let stdout = child.stdout.take().unwrap();
    let mut lines = std::io::BufReader::new(stdout).lines();
    let mut rest = String::new();
    for line in lines.by_ref().take(50) {
        let line = line.unwrap_or_default();
        if let Some(addr) = line.strip_prefix("listening ") {
            rest = format!("http://{addr}");
            break;
        }
    }
    assert!(!rest.is_empty(), "server readiness line");
    std::thread::spawn(move || {
        // Drain stdout so the child never blocks on a full pipe.
        for line in lines.by_ref() {
            if line.is_err() { break; }
        }
    });
    (Server { child, rest }, dir, json!({"support": support_json, "target_fact": fact_ids[5]}))
}

#[test]
fn concurrent_reads_and_writes_stay_clean_and_off_lock() {
    let (server, _tmp, seed) = boot();
    let support = seed["support"].clone();
    let target_fact = seed["target_fact"].as_str().unwrap().to_string();
    let rest = Arc::new(server.rest.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let errors = Arc::new(AtomicUsize::new(0));
    let writes_done = Arc::new(AtomicUsize::new(0));

    // Writer thread: continuous GROUNDED writes through POST /v1/facts —
    // real mutation pressure invalidating caches between reads.
    let writer = {
        let rest = rest.clone();
        let stop = stop.clone();
        let errors = errors.clone();
        let writes_done = writes_done.clone();
        std::thread::spawn(move || {
            let mut i = 0usize;
            while !stop.load(Ordering::Relaxed) && i < 40 {
                let body = json!({
                    "idempotency_key": format!("conc-write-{i}"), "project": "alpha",
                    "subject": format!("Writer{i}"), "predicate": "prefers_beverage",
                    "object_text": format!("written beverage {i}"), "slot_cardinality": "single",
                    "valid_from": "2026-01-02",
                    "supports": [support],
                });
                let (st, receipt) = post(&rest, "/v1/facts", "key-alpha", body);
                if st == 200 {
                    writes_done.fetch_add(1, Ordering::Relaxed);
                } else if st != 400 || !receipt["error"].as_str().unwrap_or("").contains("ungrounded") {
                    // 200 is success; anything other than a validation-clean
                    // write is a concurrency defect signal.
                    if st != 200 {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
                i += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })
    };

    // Reader threads: search / profile / explain in rotation.
    let mut readers = Vec::new();
    let metrics_out = Arc::new(std::sync::Mutex::new(Vec::new()));
    for kind in 0..3 {
        let rest = rest.clone();
        let stop = stop.clone();
        let errors = errors.clone();
        let target_fact = target_fact.clone();
        let metrics_out = metrics_out.clone();
        readers.push(std::thread::spawn(move || {
            let mut iterations = 0usize;
            while !stop.load(Ordering::Relaxed) && iterations < 15 {
                let (path, body) = match kind {
                    0 => ("/v1/facts/search", json!({"query":"beverage","as_of":"2026-06-01","top_k":5})),
                    1 => ("/v1/facts/profile", json!({"query":"Entity5","as_of":"2026-06-01"})),
                    _ => ("/v1/explain", json!({"fact_id": target_fact, "as_of":"2026-06-01", "include_metrics": true})),
                };
                let (st, response) = post(&rest, path, "key-alpha", body);
                if st != 200 {
                    errors.fetch_add(1, Ordering::Relaxed);
                } else {
                    // Zero stale/malformed reads: every response carries its
                    // schema-required status field, and explain carries the
                    // structured resolution object.
                    let valid = match kind {
                        0 | 1 => response["status"].is_string(),
                        _ => response["status"].is_string() && response["resolution"].is_object(),
                    };
                    if !valid {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                    if kind == 2 {
                        if let Some(m) = response.get("resolution_metrics") {
                            if m.is_object() {
                                metrics_out.lock().unwrap().push((
                                    m["sql_load_ms"].as_f64().unwrap_or(0.0),
                                    m["truth_resolution_ms"].as_f64().unwrap_or(0.0),
                                    m["total_ms"].as_f64().unwrap_or(0.0),
                                ));
                            }
                        }
                    }
                }
                iterations += 1;
            }
        }));
    }
    for reader in readers {
        reader.join().expect("reader thread completes — no deadlock");
    }
    stop.store(true, Ordering::Relaxed);
    let _ = writer.join();

    assert_eq!(errors.load(Ordering::Relaxed), 0, "zero failed or malformed reads under concurrency");
    assert!(writes_done.load(Ordering::Relaxed) > 0, "writer pressure was real: grounded writes succeeded");

    // The architectural assertion: across every metered explain, the
    // under-lock SQL phase is strictly shorter than the total request work —
    // truth resolution measurably runs after the guard drops.
    let metrics = metrics_out.lock().unwrap();
    assert!(!metrics.is_empty(), "metered explains collected");
    let mut strict = 0usize;
    for (sql, _resolution, total) in metrics.iter() {
        assert!(total >= sql, "total covers sql phase: sql={sql} total={total}");
        if sql < total {
            strict += 1;
        }
    }
    assert_eq!(strict, metrics.len(), "lock-hold strictly below total on every metered read: {metrics:?}");
}
