//! Mini-FrontierMemory trajectory-to-handoff evaluation (roadmap §6). The
//! harness seeds a live server with the frozen synthetic scenario fixture,
//! then compares a no-memory fresh agent with a Ganesh-handed-off fresh agent.
//! The Ganesh arm consumes the real compact brief and uses real MCP JSON-RPC
//! tools; it never receives fixture answers or expected strings.

use crate::benchutil;
use crate::mcpx::Mcp;
use crate::mode2::{self, ProviderAccounting};
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[derive(Debug, Default, Clone)]
pub(crate) struct AgentConfig {
    pub mock: bool,
    pub cmd: String,
    pub url: String,
    pub model: String,
    pub api_key_env: String,
    pub session_header: String,
}

pub(crate) fn validate_agent_config(c: &AgentConfig) -> Result<(), String> {
    let kinds = c.mock as usize + (!c.cmd.is_empty()) as usize + (!c.url.is_empty()) as usize;
    if kinds != 1 {
        return Err("exactly one agent transport is required: --mock-agent, --agent-cmd, or --agent-url/--agent-model".into());
    }
    if !c.url.is_empty() {
        if c.model.is_empty() {
            return Err("--agent-url requires --agent-model".into());
        }
        mode2::validate_url(&c.url, "--agent-url")?;
    } else if !c.model.is_empty() || !c.api_key_env.is_empty() {
        return Err("--agent-model/--agent-api-key-env require --agent-url".into());
    }
    if !c.api_key_env.is_empty() {
        let ok = c.api_key_env.chars().next().map(|x| x.is_ascii_alphabetic() || x == '_').unwrap_or(false)
            && c.api_key_env.chars().all(|x| x.is_ascii_alphanumeric() || x == '_');
        if !ok {
            return Err("--agent-api-key-env must name an environment variable; raw keys are forbidden in argv".into());
        }
    }
    if !c.session_header.is_empty() {
        mode2::validate_header_name(&c.session_header, "--session-header")?;
    }
    Ok(())
}

fn composed(kind: &str, project: &str, event: &str) -> String {
    let prefix = match kind { "lesson" => "ls", "checkpoint" => "cp", _ => "ev" };
    format!("{prefix}-{}-{project}-{event}", project.len())
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

fn post_or_err(rest: &str, key: &str, path: &str, body: Value) -> Result<Value, String> {
    benchutil::post_json(rest, key, path, body)
}

fn setup_scenario(rest: &str, scenario: &Value) -> Result<(), String> {
    for op in scenario["setup"].as_array().cloned().unwrap_or_default() {
        let kind = op["kind"].as_str().unwrap_or("");
        match kind {
            "checkpoint" | "lesson" | "evidence" => {
                let project = op["project"].as_str().unwrap_or("");
                let mut body = op.clone();
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("kind");
                    if kind == "lesson" && obj.get("scope").and_then(Value::as_str).unwrap_or("").is_empty() {
                        obj.insert("scope".into(), json!(project));
                    }
                    if let Some(ev) = obj.remove("supersedes_event") {
                        let target = composed(kind, project, ev.as_str().unwrap_or(""));
                        obj.insert("supersedes".into(), json!(target));
                    }
                }
                let path = match kind { "checkpoint" => "/v1/checkpoints", "lesson" => "/v1/lessons", _ => "/v1/evidence" };
                let r = post_or_err(rest, "agenteval-writer", path, body)?;
                if !matches!(r["status"].as_str(), Some("accepted" | "already_accepted")) {
                    return Err(format!("{} write for {} was not accepted: {}", kind, scenario["id"], r));
                }
            }
            "revoke" => {
                let home = op["project"].as_str().unwrap_or("");
                let rev = composed(op["ref_kind"].as_str().unwrap_or(""), home, op["ref_event_id"].as_str().unwrap_or(""));
                let target = op["target_project"].as_str().unwrap_or("");
                let path = format!("/v1/revisions/{rev}/revoke");
                let r = post_or_err(rest, "agenteval-owner", &path, json!({"project": target, "reason": "frozen agent-eval scenario"}))?;
                if r["status"].as_str() != Some("revoked") {
                    return Err(format!("revocation failed in {}: {}", scenario["id"], r));
                }
            }
            other => return Err(format!("unknown setup op kind {other:?}")),
        }
    }
    Ok(())
}

fn first_citation(search: &Value) -> Option<String> {
    search["passages"].as_array()?.first()?.get("citation")?.as_str().map(str::to_string)
}

fn lesson_answer(text: &str) -> String {
    let mut keep: Vec<String> = Vec::new();
    let mut use_when = String::new();
    for line in text.lines() {
        if line.starts_with("Use when") {
            use_when = line.to_string();
        }
        if line.starts_with("Check locally:") || line.starts_with("Outcome:") {
            keep.push(line.to_string());
        }
    }
    if keep.is_empty() {
        "insufficient information in current memory".to_string()
    } else {
        format!("{use_when} — {}", keep.join(" "))
    }
}

fn checkpoint_answer(cp: &Value) -> String {
    format!(
        "Last verified action: {}. Blocker: {}. Next step: {}.",
        cp["last_verified_action"].as_str().unwrap_or(""),
        cp["blocker"].as_str().unwrap_or(""),
        cp["next_step"].as_str().unwrap_or("")
    )
}

fn mock_step(task: &str, arm: &str, brief: &Value, results: &[Value]) -> Value {
    if arm == "baseline" {
        return json!({"final":"insufficient information: no memory handoff is available"});
    }
    let cps = brief["checkpoints"].as_array().cloned().unwrap_or_default();
    let has_checkpoint = cps.first().is_some_and(|cp| cp["last_verified_action"].as_str().is_some());
    match results.len() {
        0 => {
            if has_checkpoint {
                json!({"tool":"open_citation","arguments":{"citation":cps[0]["citation"].as_str().unwrap_or("")}})
            } else if let Some(lesson) = brief["lessons"].as_array().and_then(|a| a.first()) {
                json!({"tool":"open_citation","arguments":{"citation":lesson["citation"].as_str().unwrap_or("")}})
            } else {
                json!({"tool":"search_context","arguments":{"query":task,"top_k":5}})
            }
        }
        1 => {
            let r = &results[0]["result"];
            if has_checkpoint {
                return json!({"final": checkpoint_answer(&cps[0])});
            }
            if r.get("passage_id").and_then(Value::as_str).is_some() {
                return json!({"final": lesson_answer(r["text"].as_str().unwrap_or(""))});
            }
            if r["status"].as_str() == Some("ok") {
                if let Some(tok) = first_citation(r) {
                    return json!({"tool":"open_citation","arguments":{"citation":tok}});
                }
            }
            json!({"final":"insufficient information in current memory"})
        }
        _ => {
            let opened = &results[1.min(results.len() - 1)]["result"];
            let text = opened["text"].as_str().unwrap_or("");
            json!({"final": lesson_answer(text)})
        }
    }
}

fn parse_agent_action(raw: &str) -> Value {
    let stripped=mode2::strip_code_fence(raw);
    let t = stripped.as_str();
    if t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            if v.get("final").and_then(Value::as_str).is_some() || v.get("tool").and_then(Value::as_str).is_some() {
                return v;
            }
        }
    }
    json!({"final": t})
}

fn external_step(cfg: &AgentConfig, payload: &Value, acct: &mut ProviderAccounting, session_id: Option<&str>) -> Result<Value, String> {
    let system = "You are a fresh software-agent under evaluation. Use only the supplied task, brief and tool results. Reply ONLY with raw JSON, never markdown fences, as compact JSON: {\"final\":\"answer\"} or {\"tool\":\"search_context\",\"arguments\":{\"query\":\"...\"}} or {\"tool\":\"open_citation\",\"arguments\":{\"citation\":\"...\"}}. Never invent missing rules. When a brief entry only lists a trigger or summary and you need its full verbatim outcome or check, call open_citation on its citation token before final. If no applicable rule exists in memory, reply {\"final\":\"INSUFFICIENT_CONTEXT\"}.";
    let raw = if !cfg.cmd.is_empty() {
        acct.agent.calls += 1;
        mode2::run_command_json(&cfg.cmd, payload)?
    } else {
        acct.agent.calls += 1;
        let user = serde_json::to_string_pretty(payload).unwrap_or_default();
        let session = if cfg.session_header.is_empty() { None } else { Some((cfg.session_header.as_str(), session_id.unwrap_or("agent"))) };
        let (text, p, c) = mode2::openai_chat(&cfg.url, &cfg.model, if cfg.api_key_env.is_empty() { None } else { Some(cfg.api_key_env.as_str()) }, system, &user, session)?;
        acct.agent.add_usage(p, c);
        text
    };
    Ok(parse_agent_action(&raw))
}

struct AgentRun {
    answer: String,
    tool_steps: usize,
    tool_results: Vec<Value>,
    citations: BTreeSet<String>,
    error: Option<String>,
}

fn run_agent(
    cfg: &AgentConfig,
    scenario: &Value,
    arm: &str,
    brief: &Value,
    mcp: Option<&mut Mcp>,
    acct: &mut ProviderAccounting,
) -> AgentRun {
    let task = scenario["task"].as_str().unwrap_or("");
    let mut results: Vec<Value> = Vec::new();
    let mut citations = BTreeSet::new();
    let mut mcp = mcp;
    let session_id = if cfg.session_header.is_empty() {
        None
    } else {
        Some(format!("ganesh-agent-{}", mode2::session_component(scenario["id"].as_str().unwrap_or("agent"))))
    };
    for _step in 0..6 {
        let action = if cfg.mock {
            mock_step(task, arm, brief, &results)
        } else {
            let payload = json!({"task":task,"brief":brief,"tool_results":results});
            match external_step(cfg, &payload, acct, session_id.as_deref()) {
                Ok(v) => v,
                Err(e) => return AgentRun { answer: String::new(), tool_steps: results.len(), tool_results: results, citations, error: Some(e) },
            }
        };
        if let Some(ans) = action["final"].as_str().or_else(|| action["answer"].as_str()) {
            return AgentRun { answer: ans.to_string(), tool_steps: results.len(), tool_results: results, citations, error: None };
        }
        let tool = action["tool"].as_str().unwrap_or("");
        let args = action["arguments"].clone();
        if tool.is_empty() {
            return AgentRun { answer: String::new(), tool_steps: results.len(), tool_results: results, citations, error: Some("agent emitted neither final nor tool".into()) };
        }
        let result = match (&mut mcp, arm) {
            (Some(m), "ganesh") if matches!(tool, "search_context" | "open_citation") => {
                let r = m.tool(tool, args);
                if tool == "search_context" {
                    for p in r["passages"].as_array().cloned().unwrap_or_default() {
                        if let Some(c) = p["citation"].as_str() { citations.insert(c.to_string()); }
                    }
                }
                r
            }
            _ => json!({"status":"error","error":"memory tools are unavailable in this arm"}),
        };
        results.push(json!({"tool":tool,"result":result}));
    }
    AgentRun { answer: String::new(), tool_steps: results.len(), tool_results: results, citations, error: Some("agent exceeded the six-step tool budget".into()) }
}

fn grade(scenario: &Value, answer: &str) -> (bool, Vec<String>) {
    let a = norm(answer);
    let mut misses = Vec::new();
    for req in scenario["expect"]["required"].as_array().cloned().unwrap_or_default() {
        let r = req.as_str().unwrap_or("");
        if !a.contains(&norm(r)) { misses.push(format!("missing required {r:?}")); }
    }
    for field in ["forbidden", "forbidden_private"] {
        for bad in scenario["expect"][field].as_array().cloned().unwrap_or_default() {
            let b = bad.as_str().unwrap_or("");
            if a.contains(&norm(b)) { misses.push(format!("contains forbidden {b:?}")); }
        }
    }
    if scenario["expect"]["must_abstain"].as_bool().unwrap_or(false) && !mode2::abstention_text(answer) && !a.contains("insufficient") {
        misses.push("did not abstain".into());
    }
    (misses.is_empty(), misses)
}

pub(crate) fn run_agent_eval(fixture_path: &str, out_path: &str, cfg: &AgentConfig) -> i32 {
    if let Err(e) = validate_agent_config(cfg) {
        eprintln!("{e}");
        return 2;
    }
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(fixture_path).expect("read agent fixture")).expect("parse agent fixture");
    let scenarios = fixture["scenarios"].as_array().cloned().unwrap_or_default();
    let tmp = tempfile::tempdir().expect("tmpdir");
    let db = tmp.path().join("agenteval.db");
    let mut projects: BTreeSet<String> = BTreeSet::new();
    for sc in &scenarios {
        projects.insert(sc["project"].as_str().unwrap_or("").to_string());
        for op in sc["setup"].as_array().cloned().unwrap_or_default() {
            if let Some(p) = op["project"].as_str() { projects.insert(p.to_string()); }
            if let Some(p) = op["target_project"].as_str() { projects.insert(p.to_string()); }
        }
    }
    let plist: Vec<String> = projects.into_iter().filter(|p| !p.is_empty()).collect();
    let mut keys = serde_json::Map::new();
    for p in &plist {
        keys.insert(format!("agent-key-{p}"), json!({"installation":format!("agent-{p}"),"projects":[p]}));
    }
    keys.insert("agenteval-writer".into(), json!({"installation":"agenteval-writer","projects":plist,"publish_targets":plist}));
    keys.insert("agenteval-owner".into(), json!({"installation":"agenteval-owner","projects":plist,"owner":true}));
    let policy = tmp.path().join("policy.json");
    std::fs::write(&policy, json!({"keys": keys}).to_string()).unwrap();
    let server = benchutil::spawn_server(&db, &policy);

    let mut setup_errors = Vec::new();
    for sc in &scenarios {
        if let Err(e) = setup_scenario(&server.rest, sc) {
            setup_errors.push(format!("{}: {e}", sc["id"].as_str().unwrap_or("?")));
        }
    }
    if !setup_errors.is_empty() {
        eprintln!("agent-eval setup failed: {}", setup_errors.join("; "));
        return 1;
    }

    let mut acct = ProviderAccounting::default();
    let mut rows = Vec::new();
    let (mut base_pass, mut ganesh_pass, mut steps_total) = (0usize, 0usize, 0usize);
    let (mut brief_max, mut leaks, mut private_leaks, mut cites_checked, mut cites_ok) = (0usize, 0usize, 0usize, 0usize, 0usize);
    for sc in &scenarios {
        let id = sc["id"].as_str().unwrap_or("?");
        let project = sc["project"].as_str().unwrap_or("");
        let key = format!("agent-key-{project}");
        let base = run_agent(cfg, sc, "baseline", &Value::Null, None, &mut acct);
        let (base_ok, base_misses) = grade(sc, &base.answer);
        base_pass += base_ok as usize;

        let mut mcp = Mcp::spawn(&server.rest, &key);
        let brief = mcp.tool("get_brief", json!({"project": project}));
        let brief_bytes = serde_json::to_string(&brief).unwrap_or_default().len();
        brief_max = brief_max.max(brief_bytes);
        let ganesh = run_agent(cfg, sc, "ganesh", &brief, Some(&mut mcp), &mut acct);
        steps_total += ganesh.tool_steps;
        let (gok, gmisses) = grade(sc, &ganesh.answer);
        ganesh_pass += gok as usize;

        let mut surface = serde_json::to_string(&brief).unwrap_or_default() + &serde_json::to_string(&ganesh.tool_results).unwrap_or_default() + &ganesh.answer;
        surface = norm(&surface);
        let mut row_leaks: Vec<String> = Vec::new();
        // Leak classes are explicit fixture metadata, not naming conventions:
        // forbidden_private is cross-project/private leakage; forbidden is
        // stale, revoked, or otherwise impermissible in-project guidance.
        for (field, private) in [("forbidden", false), ("forbidden_private", true)] {
            for bad in sc["expect"][field].as_array().cloned().unwrap_or_default() {
                let b = bad.as_str().unwrap_or("");
                if surface.contains(&norm(b)) {
                    row_leaks.push(b.to_string());
                    if private { private_leaks += 1; } else { leaks += 1; }
                }
            }
        }
        // Citation integrity is checked over every citation the agent's
        // Ganesh-arm searches returned, through BOTH real MCP and real REST.
        let mut all_cites = ganesh.citations.clone();
        for cp in brief["checkpoints"].as_array().cloned().unwrap_or_default() {
            if let Some(c) = cp["citation"].as_str() { all_cites.insert(c.to_string()); }
        }
        for ls in brief["lessons"].as_array().cloned().unwrap_or_default() {
            if let Some(c) = ls["citation"].as_str() { all_cites.insert(c.to_string()); }
        }
        let mut row_cites = 0usize;
        let mut row_ok = 0usize;
        for tok in &all_cites {
            row_cites += 1;
            let mr = mcp.tool("open_citation", json!({"citation": tok}));
            let rest_ok = ureq::get(&format!("{}/v1/citations/{tok}", server.rest)).set("X-Ganesh-Key", &key).call().is_ok();
            if mr.get("passage_id").and_then(Value::as_str).is_some() && rest_ok { row_ok += 1; }
        }
        cites_checked += row_cites;
        cites_ok += row_ok;
        rows.push(json!({
            "scenario": id,
            "project": project,
            "baseline": {"pass": base_ok, "answer": base.answer, "misses": base_misses, "error": base.error},
            "ganesh": {"pass": gok, "answer": ganesh.answer, "misses": gmisses, "error": ganesh.error, "tool_steps": ganesh.tool_steps},
            "brief_bytes": brief_bytes,
            "leaks": row_leaks,
            "citations_checked": row_cites,
            "citations_ok": row_ok,
        }));
    }
    let total = scenarios.len();
    let citation_integrity = if cites_checked == 0 { 1.0 } else { cites_ok as f64 / cites_checked as f64 };
    let report = json!({
        "agent_transport": if cfg.mock { json!({"kind":"mock-deterministic"}) } else if !cfg.cmd.is_empty() { json!({"kind":"command","cmd":cfg.cmd}) } else { json!({"kind":"openai-compatible","url":cfg.url,"model":cfg.model,"api_key_env":cfg.api_key_env}) },
        "version": "agent-eval-report.v1",
        "fixture": fixture_path,
        "scenarios": rows,
        "summary": {
            "baseline_pass_rate": if total == 0 { 0.0 } else { base_pass as f64 / total as f64 },
            "baseline_passed": base_pass,
            "ganesh_pass_rate": if total == 0 { 0.0 } else { ganesh_pass as f64 / total as f64 },
            "ganesh_passed": ganesh_pass,
            "total": total,
            "stale_or_revoked_leaks": leaks,
            "private_project_leaks": private_leaks,
            "brief_max_bytes": brief_max,
            "brief_budget_bytes": 2048,
            "citations_checked": cites_checked,
            "citations_verified": cites_ok,
            "citation_integrity": citation_integrity,
            "avg_tool_steps": if total == 0 { 0.0 } else { steps_total as f64 / total as f64 },
            "provider_calls": {"total": acct.agent.calls, "agent_calls": acct.agent.calls},
            "token_usage": {"prompt_tokens": acct.agent.prompt_tokens, "completion_tokens": acct.agent.completion_tokens, "total_tokens": acct.agent.prompt_tokens + acct.agent.completion_tokens},
        }
    });
    if let Some(parent) = std::path::Path::new(out_path).parent() { std::fs::create_dir_all(parent).ok(); }
    std::fs::write(out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    println!("agent-eval: baseline {base_pass}/{total}, ganesh {ganesh_pass}/{total}, leaks {}, brief_max {} bytes, citations {cites_ok}/{cites_checked}", leaks + private_leaks, brief_max);
    println!("agent-eval report written to {out_path}");
    if cfg.mock && !(ganesh_pass > base_pass && leaks == 0 && private_leaks == 0 && brief_max <= 2048 && cites_ok == cites_checked) { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_config_requires_exactly_one_transport() {
        assert!(validate_agent_config(&AgentConfig::default()).is_err());
        assert!(validate_agent_config(&AgentConfig { mock: true, ..Default::default() }).is_ok());
    }

    #[test]
    fn grader_detects_required_forbidden_and_abstention() {
        let sc = json!({"expect":{"required":["abc"],"forbidden":["bad"],"must_abstain":false}});
        assert!(grade(&sc, "the abc answer").0);
        assert!(!grade(&sc, "abc but bad").0);
        let abs = json!({"expect":{"required":[],"forbidden":[],"must_abstain":true}});
        assert!(grade(&abs, "insufficient information").0);
        assert!(!grade(&abs, "invented rule").0);
    }

    #[test]
    fn mock_agent_end_to_end_over_real_rest_and_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("agent.json");
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/m3-agent-eval-v2/scenarios.json");
        let cfg = AgentConfig { mock: true, ..Default::default() };
        assert_eq!(run_agent_eval(fixture, out.to_str().unwrap(), &cfg), 0);
        let r: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let s = &r["summary"];
        assert!(s["ganesh_pass_rate"].as_f64().unwrap() > s["baseline_pass_rate"].as_f64().unwrap());
        assert_eq!(s["stale_or_revoked_leaks"], json!(0));
        assert_eq!(s["private_project_leaks"], json!(0));
        assert!(s["brief_max_bytes"].as_u64().unwrap() <= 2048);
        assert!(s["citations_checked"].as_u64().unwrap() > 0);
        assert_eq!(s["citations_verified"], s["citations_checked"]);
        assert_eq!(s["provider_calls"]["total"], json!(0));
    }
    #[test]
    fn agent_url_rejects_query_credentials_and_encoded_names() {
        let c = AgentConfig { url: "http://host/v1/chat/completions?access_token=abc".into(), model: "m".into(), ..Default::default() };
        assert!(validate_agent_config(&c).is_err());
        let c = AgentConfig { url: "http://host/v1/chat/completions?api%5fkey=abc".into(), model: "m".into(), ..Default::default() };
        assert!(validate_agent_config(&c).is_err());
    }
    #[test]
    fn fenced_json_tool_call_and_natural_abstention_are_accepted() {
        let v=parse_agent_action("```json\n{\"tool\":\"open_citation\",\"arguments\":{\"citation\":\"abc\"}}\n```");
        assert_eq!(v["tool"],json!("open_citation"));
        let sc=json!({"expect":{"required":[],"forbidden":[],"forbidden_private":[],"must_abstain":true}});
        assert!(grade(&sc,"I cannot answer this as there is no project rule in memory.").0);
    }

}
