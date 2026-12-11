//! Small process and HTTP utilities shared by the benchmark runners. Kept
//! dependency-free and deliberately boring: sibling-binary resolution, a
//! readiness-checked server child, REST helpers, citation verification and
//! RSS measurement. No benchmark scoring or retrieval logic lives here.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    let first = exe.parent().unwrap().join(name);
    // Unit-test executables can live under target/<profile>/build/<pkg>/out
    // rather than beside the workspace binaries. Walk ancestors until the
    // profile directory (or the normal binary directory) is found. This is
    // still sibling-binary execution — never cargo and never PATH lookup.
    // Never walk arbitrary ancestors up to `/`: a stale binary outside the
    // Cargo target tree must not silently replace the binary built with this
    // bench executable. Inside target/<profile>/build/... the legitimate
    // sibling is target/<profile>/<name>; stop at the target boundary.
    let in_cargo_target = exe.components().any(|c| c.as_os_str() == "target");
    for dir in exe.ancestors().skip(1) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
        if !in_cargo_target || dir.file_name().is_some_and(|n| n == "target") {
            break;
        }
    }
    first
}

pub(crate) fn run_command_json(cmdline: &str, payload: &Value) -> Result<String, String> {
    let mut parts = cmdline.split_whitespace();
    let program = parts.next().ok_or_else(|| "empty command".to_string())?;
    let mut child = Command::new(program)
        .args(parts)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {program}: {e}"))?;

    // Write stdin and drain both output pipes concurrently. Writing all input
    // before draining output can deadlock once either pipe buffer fills.
    let input = payload.to_string();
    let mut stdin = child.stdin.take().ok_or("missing stdin pipe")?;
    std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let mut stdout_pipe = child.stdout.take().ok_or("missing stdout pipe")?;
    let mut stderr_pipe = child.stderr.take().ok_or("missing stderr pipe")?;
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let r = stdout_pipe.read_to_end(&mut v).map(|_| v);
        let _ = out_tx.send(r);
    });
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let r = stderr_pipe.read_to_end(&mut v).map(|_| v);
        let _ = err_tx.send(r);
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().map_err(|e| format!("wait {program}: {e}"))? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("command timed out after 30s and was killed".to_string());
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = out_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| format!("drain stdout: {e}"))?.map_err(|e| format!("read stdout: {e}"))?;
    let stderr = err_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| format!("drain stderr: {e}"))?.map_err(|e| format!("read stderr: {e}"))?;
    if !status.success() {
        let detail: String = String::from_utf8_lossy(&stderr).chars().take(300).collect();
        return Err(format!("command exited with {}: {}", status, detail.trim()));
    }
    Ok(String::from_utf8_lossy(&stdout).to_string())
}


pub(crate) struct Server {
    pub(crate) child: Child,
    pub(crate) rest: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) fn spawn_server(db: &std::path::Path, policy: &std::path::Path) -> Server {
    let mut cmd = Command::new(sibling_binary("ganesh-server"));
    // The server resolves fixture model directories relative to its cwd.
    // Cargo unit tests run with crate-local cwds, while the documented bench
    // contract is workspace-root-relative; make spawned servers follow the
    // workspace-root contract whenever this checkout is available.
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent());
    if let Some(root) = workspace.filter(|p| p.join("Cargo.toml").exists()) {
        cmd.current_dir(root);
    }
    let mut child = cmd
        .arg("--db").arg(db)
        .arg("--bind").arg("127.0.0.1:0")
        .arg("--policy").arg(policy)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).expect("server readiness line");
    let addr = line.trim().strip_prefix("listening ").expect("listening line").to_string();
    // Keep draining stdout for the server's lifetime: dropping the pipe can
    // turn a later server log write into EPIPE/SIGPIPE mid-benchmark.
    std::thread::spawn(move || {
        let mut sink = String::new();
        loop {
            sink.clear();
            match stdout.read_line(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    Server { child, rest: format!("http://{addr}") }
}

pub(crate) fn rss_kb(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .or_else(|_| -> Result<String, std::io::Error> {
            let out = Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output()?;
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        })
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
                .or_else(|| s.trim().parse().ok())
        })
        .unwrap_or(0)
}

pub(crate) fn post_json(rest: &str, key: &str, path: &str, body: Value) -> Result<Value, String> {
    match ureq::post(&format!("{rest}{path}")).set("X-Ganesh-Key", key).send_json(body) {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("decode {path}: {e}")),
        Err(ureq::Error::Status(code, resp)) => {
            let v = resp.into_json::<Value>().unwrap_or(json!({}));
            Err(format!("http {code} {path}: {}", v["error"].as_str().unwrap_or("")))
        }
        Err(e) => Err(format!("transport {path}: {e}")),
    }
}

#[allow(dead_code)]
pub(crate) fn search(rest: &str, key: &str, question: &str, top_k: usize, as_of: Option<&str>) -> Value {
    search_soft(rest, key, question, top_k, as_of, false)
}

pub(crate) fn search_soft(rest: &str, key: &str, question: &str, top_k: usize, as_of: Option<&str>, include_abstained: bool) -> Value {
    let mut body = json!({"query": question, "key": key, "top_k": top_k, "include_abstained_passages": include_abstained});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/search", body).unwrap_or(json!({"status": "error"}))
}

/// Benchmark INCOMPLETE convention: instrumentation failure means the run may
/// look cleaner than it really was, so it can never exit as a measured success.
pub(crate) fn instrumented_exit_code(instrument_errors: usize) -> i32 {
    if instrument_errors > 0 { 3 } else { 0 }
}

pub(crate) fn brief(rest: &str, key: &str, project: &str, as_of: Option<&str>) -> Result<Value, String> {
    let mut body = json!({"project": project});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/brief", body)
}

/// Open every citation surfaced in a compact brief (checkpoints and lessons)
/// through REST. Tokens are deduplicated within the brief; unlike search hits
/// there is no passage identity in the brief entry to compare against, so a
/// permission-checked successful open is the integrity signal here.
pub(crate) fn verify_brief_citations(rest: &str, key: &str, brief: &Value) -> (usize, usize) {
    let mut tokens = std::collections::BTreeSet::new();
    for section in ["checkpoints", "lessons"] {
        for row in brief[section].as_array().cloned().unwrap_or_default() {
            if let Some(tok) = row["citation"].as_str().filter(|t| !t.is_empty()) {
                tokens.insert(tok.to_string());
            }
        }
    }
    let mut ok = 0usize;
    for tok in &tokens {
        if ureq::get(&format!("{rest}/v1/citations/{tok}")).set("X-Ganesh-Key", key).call().is_ok() {
            ok += 1;
        }
    }
    (tokens.len(), ok)
}

/// Open every citation in a search response through REST and require the
/// opened passage identity to match the returned passage identity. HTTP 200
/// alone is not integrity: a token resolving to a different revision is still
/// a failure. Returns (checked, ok).
pub(crate) fn facts_search(rest: &str, key: &str, question: &str, top_k: usize, as_of: Option<&str>) -> Value {
    let mut body = json!({"query": question, "top_k": top_k});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/facts/search", body).unwrap_or(json!({"status": "error", "facts": []}))
}

pub(crate) fn facts_profile(rest: &str, key: &str, question: &str, as_of: Option<&str>, max_facts_per_entity: usize) -> Value {
    let mut body = json!({"query": question, "max_facts_per_entity": max_facts_per_entity});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/facts/profile", body).unwrap_or(json!({"status": "error", "entity_profiles": []}))
}

pub(crate) fn verify_profile_citations(rest: &str, key: &str, response: &Value) -> (usize, usize) {
    let mut checked = 0usize;
    let mut ok = 0usize;
    for profile in response["entity_profiles"].as_array().cloned().unwrap_or_default() {
        for category in profile["categories"].as_array().cloned().unwrap_or_default() {
            for item in category["items"].as_array().cloned().unwrap_or_default() {
                for token in item["citations"].as_array().cloned().unwrap_or_default() {
                    let Some(tok) = token.as_str().filter(|t| !t.is_empty()) else { continue };
                    checked += 1;
                    if ureq::get(&format!("{rest}/v1/citations/{tok}")).set("X-Ganesh-Key", key).call().is_ok() {
                        ok += 1;
                    }
                }
            }
        }
    }
    (checked, ok)
}

/// Compact profiles for the reader without inventing or copying evidence. The
/// endpoint order is already query-prioritized; this greedy deterministic
/// projection keeps whole structured entries within an approximate character
/// budget and preserves citation tokens for auditability.
pub(crate) fn compact_entity_profiles(response: &Value, budget: usize) -> Vec<Value> {
    let mut profiles = Vec::new();
    let mut used = 24usize;
    'profiles: for profile in response["entity_profiles"].as_array().cloned().unwrap_or_default() {
        let entity = profile["entity"].as_str().unwrap_or("");
        let mut categories = Vec::new();
        for category in profile["categories"].as_array().cloned().unwrap_or_default() {
            let mut items = Vec::new();
            for item in category["items"].as_array().cloned().unwrap_or_default() {
                let compact = json!({
                    "subject": item["subject"].as_str().unwrap_or(""),
                    "predicate": item["predicate"].as_str().unwrap_or(""),
                    "object": item["object"].as_str().unwrap_or(""),
                    "valid_from": item["valid_from"].as_str().unwrap_or(""),
                    "tags": item["tags"].as_array().cloned().unwrap_or_default(),
                    "citations": item["citations"].as_array().cloned().unwrap_or_default(),
                });
                let cost = compact.to_string().len() + 24;
                if used + cost > budget {
                    continue;
                }
                used += cost;
                items.push(compact);
            }
            if !items.is_empty() {
                categories.push(json!({"name": category["name"].as_str().unwrap_or(""), "items": items}));
            }
        }
        if categories.is_empty() {
            continue;
        }
        let compact_profile = json!({"entity": entity, "categories": categories});
        used += entity.len() + 24;
        if used > budget {
            break 'profiles;
        }
        profiles.push(compact_profile);
    }
    // The greedy item accounting is intentionally conservative but approximate
    // because category/entity envelopes add overhead. Enforce the hard outer
    // bound by dropping tail items in reverse priority order; citations are
    // never partially truncated.
    while serde_json::to_string(&profiles).map(|x| x.len()).unwrap_or(0) > budget {
        let mut removed = false;
        'drop_tail: for profile in profiles.iter_mut().rev() {
            if let Some(categories) = profile["categories"].as_array_mut() {
                for category in categories.iter_mut().rev() {
                    if let Some(items) = category["items"].as_array_mut() {
                        if items.pop().is_some() {
                            removed = true;
                            break 'drop_tail;
                        }
                    }
                }
            }
        }
        if !removed {
            break;
        }
        for profile in profiles.iter_mut() {
            if let Some(categories) = profile["categories"].as_array_mut() {
                categories.retain(|category| category["items"].as_array().is_some_and(|items| !items.is_empty()));
            }
        }
        profiles.retain(|profile| profile["categories"].as_array().is_some_and(|categories| !categories.is_empty()));
    }
    profiles
}

pub(crate) fn verify_fact_citations(rest: &str, key: &str, response: &Value) -> (usize, usize) {
    let mut checked = 0usize;
    let mut ok = 0usize;
    for f in response["facts"].as_array().cloned().unwrap_or_default() {
        for token in f["citations"].as_array().cloned().unwrap_or_default() {
            let Some(tok) = token.as_str().filter(|t| !t.is_empty()) else { continue };
            checked += 1;
            if ureq::get(&format!("{rest}/v1/citations/{tok}")).set("X-Ganesh-Key", key).call().is_ok() {
                ok += 1;
            }
        }
    }
    (checked, ok)
}

pub(crate) fn verify_citations(rest: &str, key: &str, response: &Value) -> (usize, usize) {
    let mut checked = 0usize;
    let mut ok = 0usize;
    for p in response["passages"].as_array().cloned().unwrap_or_default() {
        checked += 1;
        let token = p["citation"].as_str().unwrap_or("");
        if token.is_empty() {
            continue;
        }
        let opened = match ureq::get(&format!("{rest}/v1/citations/{token}")).set("X-Ganesh-Key", key).call() {
            Ok(resp) => resp.into_json::<Value>().ok(),
            Err(_) => None,
        };
        if let Some(v) = opened {
            if v["passage_id"].as_str() == p["passage_id"].as_str() && v["revision"].as_str() == p["revision"].as_str() {
                ok += 1;
            }
        }
    }
    (checked, ok)
}

/// Mode-1's historical spot check: first returned citation, HTTP success only.
/// Kept separate so the existing zero-provider reports remain bit-identical.
pub(crate) fn verify_first_citation_mode1(rest: &str, key: &str, response: &Value) -> (usize, usize) {
    let Some(tok) = response["passages"].as_array().and_then(|a| a.first()).and_then(|p| p["citation"].as_str()) else {
        return (0, 0);
    };
    let ok = ureq::get(&format!("{rest}/v1/citations/{tok}")).set("X-Ganesh-Key", key).call().is_ok() as usize;
    (1, ok)
}

/// Whitespace/case normalization used by deterministic offline scorers.
pub(crate) fn norm_text(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}


pub(crate) fn validate_header_name(name: &str, flag: &str) -> Result<(), String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!("{flag} must be an ASCII header token using only [A-Za-z0-9-]"));
    }
    let lower = name.to_ascii_lowercase();
    let auth_or_reserved = lower.contains("authorization")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower == "auth"
        || lower.starts_with("x-auth")
        || matches!(lower.as_str(), "cookie" | "set-cookie" | "content-type" | "user-agent" | "host" | "content-length");
    if auth_or_reserved {
        return Err(format!("{flag} must not override authentication or reserved HTTP headers"));
    }
    Ok(())
}

pub(crate) fn session_component(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "x".to_string() } else { trimmed.to_string() }
}

/// Mode-2B grounding bridge: append cited supporting passages for active facts
/// when those exact citation tokens are not already present in the retrieved
/// passage set. Uses the authenticated citation-open endpoint, so ACLs and
/// token verification remain server-enforced. Best-effort and bounded.
pub(crate) fn bridge_fact_citations(rest: &str, key: &str, response: &Value, facts_response: Option<&Value>) -> (Value, usize, usize) {
    let Some(fr) = facts_response else { return (response.clone(), 0, 0) };
    let mut out = response.clone();
    let mut passages = out["passages"].as_array().cloned().unwrap_or_default();
    let mut have: std::collections::BTreeSet<String> = passages.iter().filter_map(|p| p["citation"].as_str().map(str::to_string)).collect();
    let mut added = 0usize;
    let mut checked = 0usize;
    let mut ok = 0usize;
    for fact in fr["facts"].as_array().cloned().unwrap_or_default() {
        if !matches!(fact["status"].as_str().unwrap_or(""), "active" | "conflicted") { continue; }
        for tok in fact["citations"].as_array().cloned().unwrap_or_default().iter().filter_map(Value::as_str) {
            if added >= 6 || tok.is_empty() || have.contains(tok) { continue; }
            checked += 1;
            let opened = ureq::get(&format!("{rest}/v1/citations/{tok}")).set("X-Ganesh-Key", key).call()
                .ok().and_then(|r| r.into_json::<Value>().ok());
            let Some(v) = opened else { continue };
            ok += 1;
            let rank = passages.len() as u64 + 1;
            passages.push(json!({
                "rank": rank,
                "passage_id": v["passage_id"].as_str().unwrap_or(""),
                "revision": v["revision"].as_str().unwrap_or(""),
                "section": v["section"].as_str().unwrap_or(""),
                "occurred_at": v["occurred_at"].as_str().unwrap_or(""),
                "citation": tok,
                "text": v["text"].as_str().unwrap_or(""),
                "grounded_by_fact": fact["fact_id"].as_str().unwrap_or(""),
            }));
            have.insert(tok.to_string());
            added += 1;
        }
    }
    out["passages"] = json!(passages);
    (out, checked, ok)
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn compact_entity_profiles_drops_overbudget_items_without_truncating_text() {
        let long_subject = format!("{}-subject", "s".repeat(120));
        let long_object = format!("{}-object", "o".repeat(500));
        let response = json!({"entity_profiles":[{"entity":"Alice","categories":[{"name":"work","items":[
            {"subject":long_subject,"predicate":"uses_tool","object":long_object,"valid_from":"2026-01-01","tags":[],"citations":["abc"]},
            {"subject":"Alice","predicate":"lives_in","object":"Paris","valid_from":"2026-01-01","tags":[],"citations":["def"]}
        ]}]}]});
        let compact = compact_entity_profiles(&response, 400);
        let mut retained = Vec::new();
        for profile in compact {
            for category in profile["categories"].as_array().unwrap() {
                for item in category["items"].as_array().unwrap() {
                    retained.push(item.clone());
                }
            }
        }
        assert!(!retained.is_empty());
        assert!(retained.iter().all(|i| !i["subject"].as_str().unwrap().ends_with('…') && !i["object"].as_str().unwrap().ends_with('…')));
        assert!(!retained.iter().any(|i| i["object"].as_str().unwrap() == long_object), "over-budget whole item must be dropped, not truncated");
        assert!(retained.iter().any(|i| i["object"] == "Paris"), "the intact fitting item remains complete");
    }

    #[test]
    fn norm_text_collapses_case_and_whitespace() {
        assert_eq!(norm_text("  Hello\n\tWORLD  "), "hello world");
    }

    fn one_shot_http(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut data = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = stream.read(&mut buf).expect("read request");
                if n == 0 { break; }
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data);
                if let Some(pos) = text.find("\r\n\r\n") {
                    let len = text[..pos].lines()
                        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok()))
                        .unwrap_or(0);
                    if data.len() >= pos + 4 + len { break; }
                }
            }
            let reason = if status == 200 { "OK" } else { "Internal Server Error" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).expect("write response");
            stream.flush().expect("flush response");
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn valid_empty_brief_is_ok_not_error() {
        let (rest, handle) = one_shot_http(200, r#"{"project":"p","checkpoints":[],"lessons":[]}"#);
        let brief = brief(&rest, "k", "p", None).expect("valid empty brief must be Ok");
        assert_eq!(brief["project"], "p");
        assert!(brief["checkpoints"].as_array().expect("checkpoints").is_empty());
        assert!(brief["lessons"].as_array().expect("lessons").is_empty());
        handle.join().expect("server thread");
    }

    #[test]
    fn http_error_brief_is_error_not_empty_brief() {
        let (rest, handle) = one_shot_http(500, r#"{"error":"boom"}"#);
        let err = brief(&rest, "k", "p", None).expect_err("HTTP 500 must surface");
        assert!(err.contains("http 500"), "{err}");
        handle.join().expect("server thread");
    }

    #[test]
    fn transport_error_brief_is_error_not_empty_brief() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        let err = brief(&format!("http://{addr}"), "k", "p", None).expect_err("closed port must surface");
        assert!(err.contains("transport"), "{err}");
    }

    #[test]
    fn instrument_errors_force_incomplete_exit_three() {
        assert_eq!(instrumented_exit_code(0), 0);
        assert_eq!(instrumented_exit_code(1), 3);
    }

}
