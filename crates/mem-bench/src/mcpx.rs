//! Shared stdio JSON-RPC client for the mem-mcp bridge, used by both the
//! lifecycle gate and the generic lifecheck scenario runner so REST/MCP
//! parity is asserted against the real adapter.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn sibling_binary(name: &str) -> std::path::PathBuf {
    crate::benchutil::sibling_binary(name)
}

pub struct Mcp {
    child: Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<String>,
    id: u64,
}

impl Mcp {
    pub fn spawn(rest: &str, key: &str) -> Mcp {
        let mut child = Command::new(sibling_binary(mem_brand::MCP_BIN))
            .env("MEM_REST_URL", rest)
            .env("MEM_API_KEY", key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mem-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let mut m = Mcp { child, stdin, rx, id: 0 };
        m.call("initialize", json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"lifecycle","version":"0"}}));
        m.notify("notifications/initialized");
        m
    }
    fn notify(&mut self, method: &str) {
        let msg = json!({"jsonrpc":"2.0","method":method});
        let _ = writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap());
        let _ = self.stdin.flush();
    }
    fn call(&mut self, method: &str, params: Value) -> Option<Value> {
        self.id += 1;
        let id = self.id;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).ok()?;
        self.stdin.flush().ok()?;
        loop {
            let line = self.rx.recv_timeout(Duration::from_secs(30)).ok()?;
            let v: Value = serde_json::from_str(&line).ok()?;
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v.get("result").cloned();
            }
        }
    }
    pub fn search(&mut self, query: &str, as_of: Option<&str>) -> Value {
        let mut args = json!({"query": query});
        if let Some(d) = as_of {
            args["as_of"] = json!(d);
        }
        let res = self.call("tools/call", json!({"name":"search_context","arguments":args}));
        match res {
            Some(r) => {
                let text = r.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("");
                serde_json::from_str(text).unwrap_or(json!({"status":"mcp_decode_error","raw":text}))
            }
            None => json!({"status":"mcp_error"}),
        }
    }
    /// Generic tool invocation — used by the handoff gate for the M3 tool set.
    /// Returns the decoded JSON payload, or an error-shaped value.
    pub fn tool(&mut self, name: &str, args: Value) -> Value {
        let res = self.call("tools/call", json!({"name":name,"arguments":args}));
        match res {
            Some(r) => {
                let text = r.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("").to_string();
                let err = r.get("isError").and_then(Value::as_bool).unwrap_or(false);
                if err {
                    json!({"status":"error","raw":text})
                } else {
                    serde_json::from_str(&text).unwrap_or(json!({"status":"mcp_decode_error","raw":text}))
                }
            }
            None => json!({"status":"mcp_error"}),
        }
    }
    /// The exact raw response text the tool forwarded — the byte-level
    /// REST=MCP parity surface, undecoded.
    pub fn tool_raw(&mut self, name: &str, args: Value) -> String {
        let res = self.call("tools/call", json!({"name":name,"arguments":args}));
        match res {
            Some(r) => r.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("").to_string(),
            None => String::new(),
        }
    }

    pub fn open(&mut self, token: &str) -> Value {
        let res = self.call("tools/call", json!({"name":"open_citation","arguments":{"citation":token}}));
        match res {
            Some(r) => {
                let text = r.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("").to_string();
                let err = r.get("isError").and_then(Value::as_bool).unwrap_or(false);
                if err {
                    json!({"status":"error","raw":text})
                } else {
                    serde_json::from_str(&text).unwrap_or(json!({"status":"mcp_decode_error","raw":text}))
                }
            }
            None => json!({"status":"mcp_error"}),
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mem_core::citation::sha256_hex;
    use mem_core::facts::sha256_span_prefix;
    use mem_core::store::Store;
    use mem_core::types::ManifestEntry;

    fn entry(revision: &str, project: &str) -> ManifestEntry {
        ManifestEntry {
            article_id: "parity-article".into(), title: "Parity article".into(), pageid: 0,
            revision: revision.into(), revision_url: String::new(), publisher: "t".into(), url: String::new(),
            license: "CC0".into(), license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "seed".into(), source_type: "log".into(), project: project.into(), scope: String::new(),
            authority: 0, supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
            audience: String::new(), supports: vec![],
        }
    }

    /// Boot a server over a two-fact fixture written through the real HTTP
    /// write path: one query-relevant residence fact plus unrelated trivia.
    fn boot_parity() -> (crate::benchutil::Server, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("facts.db");
        let text = "Alice lives in Paris.\nAlice went camping in the woods.";
        let mut store = Store::open(&db).unwrap();
        let mut e = entry("parity-r1", "alpha");
        e.sha256 = sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).unwrap();
        store.rebuild_index().unwrap();
        drop(store);
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, json!({"keys":{
            "key-alpha":{"installation":"alpha-owner","projects":["alpha"],"owner":true}
        }}).to_string()).unwrap();
        let server = crate::benchutil::spawn_server(&db, &policy);
        // Write both facts through the real write API.
        let detail = crate::benchutil::post_json(&server.rest, "key-alpha", "/v1/revisions/parity-r1", json!({}))
            .or_else(|_| -> Result<Value, String> {
                ureq::get(&format!("{}/v1/revisions/parity-r1", server.rest)).set(mem_brand::AUTH_HEADER, "key-alpha").call()
                    .map_err(|e| format!("{e}"))?.into_json::<Value>().map_err(|e| format!("{e}"))
            }).unwrap();
        let passages = detail["passages"].as_array().unwrap();
        let write = |key: &str, object: &str, predicate: &str, needle: &str, cardinality: &str| {
            let (pid, ptext) = passages.iter()
                .map(|p| (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string()))
                .find(|(_, t)| t.contains(needle)).expect("needle in a passage");
            let start = ptext.find(needle).unwrap();
            let end = start + needle.len();
            let body = json!({
                "idempotency_key": key, "project": "alpha", "subject": "Alice", "predicate": predicate,
                "object_text": object, "slot_cardinality": cardinality, "valid_from": "2026-01-01",
                "supports": [{"passage_id": pid, "span_start": start, "span_end": end,
                    "span_digest": sha256_span_prefix(&ptext.as_bytes()[start..end])}],
            });
            let receipt = crate::benchutil::post_json(&server.rest, "key-alpha", "/v1/facts", body).unwrap();
            assert!(matches!(receipt["status"].as_str().unwrap_or(""), "inserted" | "already_present"), "{receipt}");
        };
        write("parity-live", "Paris", "lives_in", "Alice lives in Paris", "single");
        write("parity-trivia", "camping in the woods", "went_camping", "Alice went camping in the woods", "multi");
        (server, dir)
    }

    fn rest_profile(rest: &str, args: &Value) -> Value {
        crate::benchutil::post_json(rest, "key-alpha", "/v1/facts/profile", args.clone()).unwrap()
    }

    #[test]
    fn rest_and_mcp_entity_profile_are_byte_identical() {
        let (server, _dir) = boot_parity();
        let mut mcp = Mcp::spawn(&server.rest, "key-alpha");
        let requests = vec![
            // Unpacked legacy shape: no packing keys anywhere.
            json!({"query": "Where does Alice live?", "as_of": "2026-01-15"}),
            // Packed + gated core shape with every option forwarded.
            json!({
                "query": "Which cities has Alice lived in?", "as_of": "2026-01-15",
                "token_budget": 600, "intent_gate": true, "evidence_gap_only": true,
                "exclude_fact_ids": ["never-existed"], "exclude_citations": ["0123456789abcdef01234567"],
            }),
            // Pre-SQL intent-gated response parity.
            json!({"query": "Where does Alice live?", "intent_gate": true}),
            // Zero-budget deterministic gate-out.
            json!({"query": "Which cities has Alice lived in?", "token_budget": 0}),
        ];
        for args in &requests {
            let rest_body = rest_profile(&server.rest, args);
            let mcp_body = mcp.tool("get_entity_profile", args.clone());
            assert_eq!(
                serde_json::to_string(&rest_body).unwrap(),
                serde_json::to_string(&mcp_body).unwrap(),
                "REST and MCP payloads diverge for {args}"
            );
            assert_ne!(mcp_body["status"].as_str().unwrap_or(""), "mcp_error", "{mcp_body}");
        }
        // Invalid input: REST rejects with a client error; MCP surfaces the
        // same rejection as a tool error naming the status — never silent.
        let bad = json!({"query": "q", "token_budget": 99999});
        assert!(crate::benchutil::post_json(&server.rest, "key-alpha", "/v1/facts/profile", bad.clone()).is_err());
        let err = mcp.tool("get_entity_profile", bad);
        assert_eq!(err["status"], "error", "invalid input surfaces as tool error: {err}");
        assert!(err["raw"].as_str().unwrap_or("").contains("400"), "{err}");
    }
}
