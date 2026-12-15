//! Write-time consolidation hook shared by the conversational benchmarks.
//! This module deliberately shells out to the sibling `mem-capture`
//! binary rather than reimplementing any tier-2 write logic: the benchmark
//! measures the hardened PR-2B path exactly as deployed.

use crate::benchutil;
use crate::mode2::{Mode2Runtime, ProviderAccounting, Transport};
use serde_json::{json, Value};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

fn owner_revisions(rest: &str, key: &str, project: &str) -> Result<Vec<Value>, String> {
    let url = format!("{rest}/v1/revisions?project={}", url_encode(project));
    match ureq::get(&url).set(mem_brand::AUTH_HEADER, key).call() {
        Ok(resp) => {
            let v: Value = resp.into_json().map_err(|e| format!("decode owner revisions: {e}"))?;
            Ok(v["revisions"].as_array().cloned().unwrap_or_default())
        }
        Err(ureq::Error::Status(code, resp)) => {
            let v = resp.into_json::<Value>().unwrap_or(json!({}));
            Err(format!("http {code} /v1/revisions: {}", v["error"].as_str().unwrap_or("")))
        }
        Err(e) => Err(format!("owner revisions transport: {e}")),
    }
}

fn date10(s: &str) -> &str {
    s.get(..10).unwrap_or(s)
}

/// Invoke the real sibling consolidator in PR-2B direct mode. The benchmark
/// never writes tier-2 rows itself: every proposal passes through
/// mem-capture validation and the authenticated mem-server write API.
/// Post-write verification uses the owner read API to check project isolation
/// and source-date chronology of evidence/checkpoint rows.
pub(crate) struct ConsolidationContext<'a> {
    pub runtime: &'a Mode2Runtime,
    pub input_path: &'a std::path::Path,
    pub store_path: &'a std::path::Path,
    pub facts_sessions_dir: Option<&'a std::path::Path>,
    pub project: &'a str,
    pub rest: &'a str,
    pub writer_key: &'a str,
    pub owner_key: &'a str,
    pub min_date: &'a str,
    pub max_date: &'a str,
    pub session_id: Option<&'a str>,
}

pub(crate) fn consolidate_direct(
    cx: &ConsolidationContext<'_>,
    acct: &mut ProviderAccounting,
) -> Result<Value, String> {
    let runtime = cx.runtime;
    let project = cx.project;
    let rest = cx.rest;
    let owner_key = cx.owner_key;
    let min_date = cx.min_date;
    let max_date = cx.max_date;
    let Some(transport) = &runtime.consolidator else {
        return Ok(Value::Null);
    };
    acct.consolidator.calls += 1;
    let mut cmd = Command::new(benchutil::sibling_binary(mem_brand::CAPTURE_BIN));
    cmd.arg("consolidate")
        .arg("--project").arg(project)
        .arg("--profile").arg(&runtime.consolidate_profile)
        .arg("--rpm-delay-ms").arg(runtime.rpm_delay_ms.to_string());
    if let Some(effort) = &runtime.consolidate_reasoning_effort { cmd.arg("--reasoning-effort").arg(effort); }
    cmd.arg("--concurrency").arg(runtime.consolidate_concurrency.to_string());
    if let (Some(header), Some(session_id)) = (runtime.session_header.as_deref(), cx.session_id) {
        cmd.arg("--session-header").arg(header).arg("--session-id").arg(session_id);
    }
    if runtime.consolidate_profile == "facts" {
        let dir = cx.facts_sessions_dir.ok_or("facts consolidation profile requires exported per-session JSON directory")?;
        cmd.arg("--source-dir").arg(dir);
    } else {
        cmd.arg("--input").arg(cx.input_path);
    }
    cmd.arg("--apply")
        .arg("--mode").arg("direct")
        .env("MEM_REST_URL", rest)
        .env("MEM_API_KEY", cx.writer_key)
        .env_remove("MEM_SPOOL_DIR")
        // The legacy spelling must be cleared too: dual-prefix resolution in the
        // child would otherwise observe a caller-provided GANESH_SPOOL_DIR and
        // silently flip this forced-direct invocation into spool mode.
        .env_remove("GANESH_SPOOL_DIR")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match transport {
        Transport::Command(processor) => {
            cmd.arg("--processor-cmd").arg(processor);
        }
        Transport::OpenAi { url, model, api_key_env } => {
            cmd.arg("--openai-compat-url").arg(url).arg("--model").arg(model);
            if let Some(env) = api_key_env {
                cmd.arg("--api-key-env").arg(env);
            }
        }
    }
    let mut child=cmd.spawn().map_err(|e| format!("spawn mem-capture consolidate: {e}"))?;
    let mut op=child.stdout.take().ok_or("missing capture stdout")?;
    let mut ep=child.stderr.take().ok_or("missing capture stderr")?;
    let (otx,orx)=std::sync::mpsc::channel();let (etx,erx)=std::sync::mpsc::channel();
    std::thread::spawn(move||{let mut v=Vec::new();let r=op.read_to_end(&mut v).map(|_|v);let _=otx.send(r);});
    std::thread::spawn(move||{let mut v=Vec::new();let r=ep.read_to_end(&mut v).map(|_|v);let _=etx.send(r);});
    let secs=mem_brand::env_var("CAPTURE_TIMEOUT_SECS").ok().and_then(|v|v.parse().ok()).unwrap_or(1200);
    let deadline=Instant::now()+Duration::from_secs(secs);
    let status=loop{match child.try_wait().map_err(|e| format!("wait mem-capture: {e}"))?{
        Some(x)=>break x,
        None if Instant::now()>=deadline=>{let _=child.kill();let _=child.wait();return Err(format!("mem-capture consolidate timed out after {secs}s"))},
        None=>std::thread::sleep(Duration::from_millis(10)),
    }};
    let ob=orx.recv_timeout(Duration::from_secs(2)).map_err(|e| format!("drain capture stdout: {e}"))?.map_err(|e| e.to_string())?;
    let eb=erx.recv_timeout(Duration::from_secs(2)).map_err(|e| format!("drain capture stderr: {e}"))?.map_err(|e| e.to_string())?;
    let out=std::process::Output{status,stdout:ob,stderr:eb};
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let report: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| {
            if stderr.contains("processor output is not valid proposal JSON") {
                format!("malformed processor output: {}", stderr.chars().take(240).collect::<String>())
            } else {
                format!("consolidator output was not JSON ({e}); stdout={} stderr={}", stdout.chars().take(240).collect::<String>(), stderr.chars().take(240).collect::<String>())
            }
        })?;
    if let Some(u) = report.get("token_usage") {
        acct.consolidator.add_usage(
            u["prompt_tokens"].as_u64().unwrap_or(0),
            u["completion_tokens"].as_u64().unwrap_or(0),
        );
    }
    // Per-session extraction makes several processor calls inside one
    // consolidation invocation. The one-call optimistic increment above is
    // only the transport attempt; use the child process's machine-readable
    // count so provider accounting remains scientifically honest.
    let child_calls = report["provider_calls"].as_u64().unwrap_or(1);
    if child_calls > 1 {
        acct.consolidator.calls += child_calls - 1;
    }
    if runtime.consolidate_profile == "facts" {
        if !out.status.success() {
            let detail = format!("session_errors={} server_rejections={} stdout={} stderr={}",
                report["session_errors"].to_string().chars().take(300).collect::<String>(),
                report["server_rejections"].to_string().chars().take(300).collect::<String>(),
                stdout.chars().take(160).collect::<String>(),
                stderr.chars().take(240).collect::<String>());
            let tolerable_partial_rejections = report["locally_rejected"].as_u64().unwrap_or(0) > 0
                && report["sessions_failed"].as_u64().unwrap_or(0) == 0
                && report["server_rejected"].as_u64().unwrap_or(0) == 0;
            if !tolerable_partial_rejections {
                return Err(format!("facts consolidation failed: {detail}"));
            }
        }
    } else if !out.status.success() {
        let local_rejections = report["rejected_locally"].as_array().map(|a| a.len()).unwrap_or(0);
        let landed = report["accepted"].as_u64().unwrap_or(0) + report["already_accepted"].as_u64().unwrap_or(0);
        let server_rejections = report["rejected_by_server"].as_array().map(|a| a.len()).unwrap_or(0);
        if local_rejections > 0 && landed == 0 && server_rejections == 0 {
            return Err(format!("local validation rejected all consolidated records: {}", report["rejected_locally"].to_string().chars().take(500).collect::<String>()));
        }
        if !(local_rejections > 0 && landed > 0 && server_rejections == 0) {
            return Err(format!("mem-capture consolidate exited with {}: {}", out.status, stderr.chars().take(300).collect::<String>()));
        }
    }
    if report["project"].as_str() != Some(project) {
        return Err(format!("consolidator project mismatch: expected {project}, report says {:?}", report["project"]));
    }
    if runtime.consolidate_profile == "facts" {
        if report["sessions_failed"].as_u64().unwrap_or(0) > 0 {
            return Err(format!("facts consolidation had session failures: {}", report["sessions_failed"]));
        }
        if report["server_rejected"].as_u64().unwrap_or(0) > 0 {
            return Err(format!("server rejected fact writes: {}", report["server_rejections"]));
        }
        let cardinality = match mem_core::store::Store::open(cx.store_path)
            .and_then(|store| mem_core::facts::cardinality_status_counts(&store))
        {
            Ok((single_active, single_conflicted, multi_active, multi_conflicted)) => json!({
                "single_active": single_active,
                "single_conflicted": single_conflicted,
                "multi_active": multi_active,
                "multi_conflicted": multi_conflicted,
            }),
            Err(e) => return Err(format!("fact cardinality diagnostics failed: {e}")),
        };
        return Ok(json!({"report": report, "verification": {"facts_profile": true, "generated_records": report["inserted"].as_u64().unwrap_or(0) + report["merged"].as_u64().unwrap_or(0) + report["already_present"].as_u64().unwrap_or(0), "cardinality": cardinality, "violations": []}}));
    }
    if report["rejected_by_server"].as_array().is_some_and(|a| !a.is_empty()) {
        return Err(format!("server rejected consolidated records: {}", report["rejected_by_server"]));
    }

    let rows = owner_revisions(rest, owner_key, project)?;
    let generated: Vec<&Value> = rows
        .iter()
        .filter(|r| matches!(r["source_type"].as_str(), Some("consolidation" | "checkpoint" | "lesson")))
        .collect();
    let mut violations: Vec<String> = Vec::new();
    let today = mem_core::types::now_iso();
    let mut write_stamped_lessons = 0usize;
    for row in &generated {
        let rev = row["revision"].as_str().unwrap_or("");
        let source_type = row["source_type"].as_str().unwrap_or("");
        if row["project"].as_str() != Some(project) {
            violations.push(format!("{rev} escaped into project {:?}", row["project"]));
        }
        let audience = row["audience"].as_str().unwrap_or("");
        if audience.split(',').map(str::trim).any(|a| !a.is_empty() && a != project) {
            violations.push(format!("{rev} has cross-project audience {audience:?} in isolated benchmark mode"));
        }
        let occurred = row["occurred_at"].as_str().unwrap_or("");
        let d = date10(occurred);
        let in_source_range = !d.is_empty() && !max_date.is_empty() && d <= max_date;
        if source_type == "lesson" && d == today && !in_source_range {
            // PR-2B deliberately permits timeless lessons; the service stamps
            // them at consolidation time. Count them honestly rather than
            // treating the write-time stamp as evidence-time rewriting.
            write_stamped_lessons += 1;
        } else if !in_source_range {
            violations.push(format!("{rev} occurred_at {occurred:?} outside source chronology {min_date}..{max_date}"));
        }
    }
    let verification = json!({
        "project_isolation_ok": violations.iter().all(|v| !v.contains("project")),
        "chronology_ok": violations.iter().all(|v| !v.contains("occurred_at")),
        "generated_records": generated.len(),
        "write_stamped_lessons": write_stamped_lessons,
        "violations": violations,
    });
    if !verification["violations"].as_array().unwrap().is_empty() {
        return Err(format!("consolidation verification failed: {}", verification["violations"]));
    }
    Ok(json!({"report": report, "verification": verification}))
}
