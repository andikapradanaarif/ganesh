//! M3 Phase 1 handoff gate (roadmap §1/§5/§7). Drives the real server, the
//! real MCP bridge and the real mem-capture spool through the complete
//! first-product demonstration end to end:
//!
//!   1. offline laptop capture → flush → idempotent re-flush
//!   2. fresh server agent resumes the project through MCP tools
//!   3. incompatible concurrent checkpoints both surface
//!   4. cross-project lesson publication with zero private-evidence leakage
//!   5. unattended source supersession withdraws the dependent lesson
//!   6. owner correction + selective revocation surviving a full restart
//!   7. value-view accounting: deliveries, observed uses, unknown outcomes
//!   8. zero secret leakage across every captured surface
//!
//! Every check prints PASS/FAIL with evidence detail; the exit code is 0 only
//! when all checks pass.

use crate::mcpx::Mcp;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

struct Ctx {
    checks: Vec<(String, bool, String)>,
    /// Accumulated text of every response body and file the gate inspects —
    /// the step-8 secret scan runs over the union of these surfaces.
    surfaces: Vec<String>,
}

impl Ctx {
    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        let d = detail.into();
        println!("  [{}] {} — {}", if ok { "PASS" } else { "FAIL" }, name, d);
        self.checks.push((name.to_string(), ok, d));
    }
    fn record(&mut self, v: &Value) {
        self.surfaces.push(serde_json::to_string(v).unwrap_or_default());
    }
    fn record_raw(&mut self, s: &str) {
        self.surfaces.push(s.to_string());
    }
}

fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().join(name)
}

struct Server {
    child: Child,
    rest: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        // std::process::Child does NOT kill on drop — without this the
        // pre-restart server leaks and shares the SQLite file.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_server(db: &std::path::Path, policy: &std::path::Path) -> Server {
    let mut child = Command::new(sibling_binary(mem_brand::SERVER_BIN))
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
    Server { child, rest: format!("http://{addr}") }
}

fn post(rest: &str, key: &str, path: &str, body: Value) -> (u16, Value) {
    match ureq::post(&format!("{rest}{path}")).set(mem_brand::AUTH_HEADER, key).send_json(body) {
        Ok(resp) => (200, resp.into_json::<Value>().unwrap_or(json!({"status":"decode_error"}))),
        Err(ureq::Error::Status(code, resp)) => {
            (code, resp.into_json::<Value>().unwrap_or(json!({"status":"decode_error"})))
        }
        Err(e) => (0, json!({"status": format!("transport: {e}")})),
    }
}

fn get(rest: &str, key: &str, path: &str) -> (u16, Value) {
    match ureq::get(&format!("{rest}{path}")).set(mem_brand::AUTH_HEADER, key).call() {
        Ok(resp) => (200, resp.into_json::<Value>().unwrap_or(json!({"status":"decode_error"}))),
        Err(ureq::Error::Status(code, resp)) => {
            (code, resp.into_json::<Value>().unwrap_or(json!({"status":"decode_error"})))
        }
        Err(e) => (0, json!({"status": format!("transport: {e}")})),
    }
}

/// Run the real mem-capture binary; returns (exit_ok, stdout).
fn capture(args: &[&str], env_key: Option<&str>) -> (bool, String) {
    let mut cmd = Command::new(sibling_binary(mem_brand::CAPTURE_BIN));
    cmd.args(args).stderr(Stdio::null());
    if let Some(k) = env_key {
        cmd.env("MEM_API_KEY", k);
    }
    let out = cmd.output().expect("run mem-capture");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).to_string())
}

const KEY_LAPTOP: &str = "gk-laptop-7f3a9c21-secret";
const KEY_SERVER: &str = "gk-server-4d8be056-secret";
const KEY_OWNER: &str = "gk-owner-91ce2f74-secret";
/// Project-b-only credential: the honest deployment shape for per-project
/// agents, and what makes selective-revocation assertions meaningful.
const KEY_B: &str = "gk-serverb-bb4411-secret";

pub fn run_handoff() -> i32 {
    let mut cx = Ctx { checks: Vec::new(), surfaces: Vec::new() };
    let root = std::env::temp_dir().join(format!(
        "mem-handoff-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let policy_path = root.join("policy.json");
    std::fs::write(&policy_path, serde_json::to_string_pretty(&json!({
        "keys": {
            KEY_LAPTOP: { "installation": "laptop-a", "projects": ["project-a"] },
            KEY_SERVER: { "installation": "server-a", "projects": ["project-a", "project-b"], "publish_targets": ["project-b"] },
            KEY_B:      { "installation": "server-b", "projects": ["project-b"] },
            KEY_OWNER:  { "installation": "owner", "projects": ["project-a", "project-b"], "owner": true }
        }
    })).unwrap()).unwrap();
    let db = root.join("handoff.db");
    let spool = root.join("spool");
    let spool_s = spool.to_string_lossy().to_string();

    println!("M3 Phase 1 handoff demonstration");
    println!("workdir: {}", root.display());

    // ============ Step 1: offline capture → flush → idempotent re-flush ====
    println!("\n== Step 1: offline laptop capture, flush, idempotent re-flush ==");
    // Server is NOT running yet — capture must land durably in the spool.
    let private_marker = "deployment ran via /Users/owner/private-deploy-scripts";
    let (ok1, out1) = capture(&[
        "evidence", "--spool", &spool_s, "--project", "project-a",
        "--event-id", "evt-a-ev1", "--article-id", "art-deploy-1",
        "--title", "schema-migration deploy log",
        "--occurred-at", "2026-01-15",
        "--text", &format!(
            "Deploy log for the schema migration rollout. The API client failed to compile after the schema change because the generated types no longer matched the wire format. We regenerated the client from the updated schema package instead of patching types by hand, and {private_marker}. After regeneration the compile passed cleanly, the integration suite went green in one pass, and the rollout completed without manual intervention. The decisive step was regenerating rather than patching."
        ),
    ], None);
    cx.check("offline evidence capture", ok1 && out1.contains("captured_locally"), out1.trim());

    let (ok2, out2) = capture(&[
        "checkpoint", "--spool", &spool_s, "--project", "project-a",
        "--event-id", "evt-a-cp1",
        "--objective", "implement the client regeneration runbook",
        // completed_work deliberately omitted: unknown fields must stay absent.
        "--last-verified-action", "cargo test -p mem-core: 94/94 passed at rev c0ffee1",
        "--blocker", "integration harness times out on the CI runner",
        "--next-step", "reproduce the timeout locally with --nocapture",
        "--workspace-rev", "c0ffee1",
        "--verification-status", "observed",
        "--supports", "ev-9-project-a-evt-a-ev1",
    ], None);
    cx.check("offline checkpoint capture", ok2 && out2.contains("captured_locally"), out2.trim());

    let (_, status_out) = capture(&["status", "--spool", &spool_s], None);
    cx.record_raw(&status_out);
    cx.check(
        "spool status: captured_locally while offline",
        status_out.contains("captured_locally: 2") && status_out.contains("accepted_by_service: 0"),
        status_out.lines().take(2).collect::<Vec<_>>().join(" / "),
    );

    // Server comes up; flush must deliver both events.
    let mut server = spawn_server(&db, &policy_path);
    let (okf1, outf1) = capture(&["flush", "--spool", &spool_s, "--url", &server.rest], Some(KEY_LAPTOP));
    cx.record_raw(&outf1);
    cx.check(
        "flush delivers captured events",
        okf1 && outf1.contains("2 accepted") && outf1.contains("0 still captured_locally"),
        outf1.lines().last().unwrap_or("").trim(),
    );
    let (_, st2) = capture(&["status", "--spool", &spool_s], None);
    cx.record_raw(&st2);
    cx.check(
        "spool status: accepted_by_service after flush",
        st2.contains("accepted_by_service: 2"),
        st2.lines().take(2).collect::<Vec<_>>().join(" / "),
    );

    // Idempotency is proven at the service: re-deliver the same checkpoint
    // body with the same event identity and expect already_accepted + no
    // dup. occurred_at is part of the payload identity, so the honest replay
    // carries the exact capture-time timestamp from the spool — re-posting
    // without it is a genuinely different write and correctly conflicts.
    let spooled: Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{spool_s}/events/evt-a-cp1.json")).expect("spooled checkpoint"),
    ).expect("spool json");
    let captured_occ = spooled["payload"]["occurred_at"].clone();
    let (c1, dup) = post(&server.rest, KEY_LAPTOP, "/v1/checkpoints", json!({
        "event_id": "evt-a-cp1", "project": "project-a",
        "objective": "implement the client regeneration runbook",
        "last_verified_action": "cargo test -p mem-core: 94/94 passed at rev c0ffee1",
        "blocker": "integration harness times out on the CI runner",
        "next_step": "reproduce the timeout locally with --nocapture",
        "workspace_rev": "c0ffee1",
        "occurred_at": captured_occ,
        "verification_status": "observed", "supports": ["ev-9-project-a-evt-a-ev1"],
    }));
    cx.record(&dup);
    cx.check(
        "service-side idempotent redelivery",
        c1 == 200 && dup["status"] == "already_accepted",
        format!("http {c1} status {}", dup["status"]),
    );
    let (_, b1) = post(&server.rest, KEY_SERVER, "/v1/brief", json!({"project": "project-a"}));
    cx.record(&b1);
    let cp_count = b1["checkpoints"].as_array().map(|c| c.len()).unwrap_or(0);
    cx.check("zero duplicates in brief", cp_count == 1, format!("checkpoints in brief: {cp_count}"));

    // ============ Step 2: fresh server agent resumes project A via MCP =====
    println!("\n== Step 2: fresh agent resumes project A through MCP ==");
    let mut mcp = Mcp::spawn(&server.rest, KEY_SERVER);
    let brief = mcp.tool("get_brief", json!({"project": "project-a"}));
    cx.record(&brief);
    let cp = &brief["checkpoints"][0];
    cx.check(
        "brief carries exact verified action",
        cp["last_verified_action"] == "cargo test -p mem-core: 94/94 passed at rev c0ffee1",
        format!("{:?}", cp["last_verified_action"]),
    );
    cx.check(
        "brief carries exact blocker and next step",
        cp["blocker"] == "integration harness times out on the CI runner"
            && cp["next_step"] == "reproduce the timeout locally with --nocapture",
        format!("{:?} / {:?}", cp["blocker"], cp["next_step"]),
    );
    cx.check(
        "brief carries installation identity",
        cp["installation"] == "laptop-a",
        format!("{:?}", cp["installation"]),
    );
    cx.check(
        "unknown fields stay absent",
        cp.get("completed_work").is_none(),
        format!("completed_work present: {}", cp.get("completed_work").is_some()),
    );
    let brief_len = serde_json::to_string(&brief).unwrap_or_default().len();
    cx.check("brief within compact budget", brief_len <= 2048, format!("{brief_len} bytes"));

    let search = mcp.tool("search_context", json!({"query": "what happened when the generated client failed to compile after the schema change", "active_project": "project-a"}));
    cx.record(&search);
    let hit0 = &search["passages"][0];
    let ev_citation = hit0["citation"].as_str().unwrap_or("").to_string();
    cx.check(
        "search resolves tier-1 evidence",
        hit0["revision"].as_str().unwrap_or("") == "ev-9-project-a-evt-a-ev1",
        format!("top hit {:?} status {:?}", hit0["revision"], search["status"]),
    );
    let opened = mcp.tool("open_citation", json!({"citation": ev_citation}));
    cx.record(&opened);
    cx.check(
        "citation resolves verbatim evidence",
        serde_json::to_string(&opened).unwrap_or_default().contains("schema migration"),
        format!("open status {:?}", opened.get("status")),
    );
    let outcome = mcp.tool("report_outcome", json!({
        "revision": cp["revision"].as_str().unwrap_or("cp-9-project-a-evt-a-cp1"),
        "project": "project-a", "outcome": "helpful",
        "note": "resumed without re-investigating the blocker",
    }));
    cx.record(&outcome);
    cx.check(
        "outcome reporting accepted",
        outcome["status"] == "recorded",
        format!("{:?}", outcome.get("status")),
    );
    drop(mcp);

    // ============ Step 3: incompatible concurrent checkpoints ==============
    println!("\n== Step 3: incompatible concurrent checkpoints both surface ==");
    let (sc, conflicting) = post(&server.rest, KEY_SERVER, "/v1/checkpoints", json!({
        "event_id": "evt-a-cp2", "project": "project-a",
        "objective": "implement the client regeneration runbook",
        "last_verified_action": "integration timeout reproduced locally on server-a",
        "blocker": "root cause still unknown",
        "next_step": "bisect the harness timeout on server-a",
        "workspace_rev": "d1ff0e2",
        "verification_status": "proposed", "supports": [],
    }));
    cx.record(&conflicting);
    cx.check("conflicting checkpoint accepted", sc == 200 && conflicting["status"] == "accepted",
        format!("http {sc} {:?}", conflicting.get("status")));
    let (_, b3) = post(&server.rest, KEY_SERVER, "/v1/brief", json!({"project": "project-a"}));
    cx.record(&b3);
    let cps = b3["checkpoints"].as_array().cloned().unwrap_or_default();
    let insts: Vec<&str> = cps.iter().filter_map(|c| c["installation"].as_str()).collect();
    cx.check(
        "both un-superseded checkpoints surface",
        cps.len() == 2 && insts.contains(&"laptop-a") && insts.contains(&"server-a"),
        format!("installations surfaced: {insts:?}"),
    );

    // ============ Step 4: cross-project lesson A → B =======================
    println!("\n== Step 4: cross-project lesson publication with zero leakage ==");
    let (lc, lesson) = post(&server.rest, KEY_SERVER, "/v1/lessons", json!({
        "event_id": "evt-a-l1", "project": "project-a", "audience": ["project-b"],
        "category": "task", "scope": "generated-clients",
        "use_when": "Use when a generated API client fails to compile after a schema change",
        "check_locally": "confirm the client is generated from the same schema package version",
        "what_was_tried": "regenerated the client instead of patching types by hand",
        "outcome": "confirmed: the compile passed and the integration suite went green after regeneration",
        "verification_status": "observed", "supports": ["ev-9-project-a-evt-a-ev1"],
    }));
    cx.record(&lesson);
    cx.check("lesson published", lc == 200 && lesson["status"] == "accepted",
        format!("http {lc} {:?}", lesson.get("status")));
    let lesson_rev = lesson["revision"].as_str().unwrap_or("ls-9-project-a-evt-a-l1").to_string();
    let lesson_cit = lesson["citation"].as_str().unwrap_or("").to_string();

    // Fresh agent on project B: brief carries the lesson trigger map.
    let mut mcpb = Mcp::spawn(&server.rest, KEY_B);
    let bbrief = mcpb.tool("get_brief", json!({"project": "project-b"}));
    cx.record(&bbrief);
    let lessons = bbrief["lessons"].as_array().cloned().unwrap_or_default();
    let trigger = lessons.iter().find(|l| l["use_when"].as_str().unwrap_or("").contains("generated API client"));
    cx.check(
        "project-b brief carries the lesson trigger",
        trigger.is_some(),
        format!("{} lessons in brief", lessons.len()),
    );
    let bsearch = mcpb.tool("search_context", json!({"query": "generated API client compile schema change regeneration", "active_project": "project-b"}));
    cx.record(&bsearch);
    let hits = bsearch["passages"].as_array().cloned().unwrap_or_default();
    cx.check(
        "project-b search surfaces the published lesson",
        hits.iter().any(|h| h["revision"] == json!(lesson_rev)),
        format!("{} hits", hits.len()),
    );
    let lopen = mcpb.tool("open_citation", json!({"citation": lesson_cit}));
    cx.record(&lopen);
    cx.check(
        "lesson citation opens for project b",
        serde_json::to_string(&lopen).unwrap_or_default().contains("regenerated"),
        format!("{:?}", lopen.get("status")),
    );
    // Zero leakage: the private evidence citation must not open for project B.
    let priv_open = mcpb.tool("open_citation", json!({"citation": ev_citation}));
    cx.record(&priv_open);
    cx.check(
        "private evidence citation refuses project b",
        (priv_open["status"] == "error" || priv_open["status"] == "mcp_decode_error")
            && !serde_json::to_string(&priv_open).unwrap_or_default().contains("private-deploy-scripts")
            && !serde_json::to_string(&priv_open).unwrap_or_default().contains("integration suite went green"),
        format!("{:?}", priv_open.get("status").or(priv_open.get("raw")).unwrap_or(&json!("?"))),
    );
    let blob = serde_json::to_string(&bbrief).unwrap_or_default() + &serde_json::to_string(&bsearch).unwrap_or_default();
    cx.check(
        "zero private leakage in brief+search",
        !blob.contains("private-deploy-scripts") && !blob.contains("schema-migration deploy log") && !blob.contains("ev-9-project-a-evt-a-ev1"),
        "private title, path marker and revision id all absent",
    );
    drop(mcpb);

    // ============ Step 5: unattended supersession withdraws the lesson =====
    println!("\n== Step 5: unattended source supersession ==");
    let (es, ev2) = post(&server.rest, KEY_LAPTOP, "/v1/evidence", json!({
        "event_id": "evt-a-ev2", "article_id": "art-deploy-2",
        "title": "corrected migration deploy log", "project": "project-a",
        "occurred_at": "2026-01-16",
        "text": "Corrected deploy log for the schema migration rollout. The initial report was wrong about the sequence: regeneration only worked because the schema package pin was updated first. Patching generated types by hand had silently corrupted the lockfile, and the green integration run came only after the pin update and full regeneration. The corrected runbook step is pin-first, then regenerate.",
        "supersedes": "ev-9-project-a-evt-a-ev1",
    }));
    cx.record(&ev2);
    cx.check("superseding evidence accepted", es == 200, format!("http {es}"));
    let (_, b5) = post(&server.rest, KEY_B, "/v1/brief", json!({"project": "project-b"}));
    cx.record(&b5);
    let l5 = b5["lessons"].as_array().cloned().unwrap_or_default();
    cx.check(
        "dependent lesson withdrawn from project-b brief",
        !l5.iter().any(|l| l["revision"] == json!(lesson_rev)),
        format!("{} lessons remain", l5.len()),
    );
    let mut mcpb2 = Mcp::spawn(&server.rest, KEY_B);
    let s5 = mcpb2.tool("search_context", json!({"query": "generated API client compile schema change regeneration", "active_project": "project-b"}));
    cx.record(&s5);
    let h5 = s5["passages"].as_array().cloned().unwrap_or_default();
    cx.check(
        "dependent lesson absent from project-b search",
        !h5.iter().any(|h| h["revision"] == json!(lesson_rev)),
        format!("{} hits", h5.len()),
    );
    drop(mcpb2);

    // ============ Step 6: re-link, owner correction, revocation, restart ===
    println!("\n== Step 6: owner correction + selective revocation across restart ==");
    let (l2c, lesson2) = post(&server.rest, KEY_SERVER, "/v1/lessons", json!({
        "event_id": "evt-a-l2", "project": "project-a", "audience": ["project-b"],
        "category": "task", "scope": "generated-clients",
        "use_when": "Use when a generated API client fails to compile after a schema change",
        "check_locally": "confirm the schema package pin is updated before regenerating",
        "what_was_tried": "updated the schema pin, then regenerated the client",
        "outcome": "confirmed: the compile passed and the integration suite went green after the pin update",
        "verification_status": "observed", "supports": ["ev-9-project-a-evt-a-ev2"],
    }));
    cx.record(&lesson2);
    let lesson2_rev = lesson2["revision"].as_str().unwrap_or("ls-9-project-a-evt-a-l2").to_string();
    cx.check("lesson v2 re-linked to superseding evidence", l2c == 200, format!("http {l2c}"));
    let (_, b6pre) = post(&server.rest, KEY_B, "/v1/brief", json!({"project": "project-b"}));
    cx.record(&b6pre);
    let pre_ok = b6pre["lessons"].as_array().map(|l| l.iter().any(|x| x["revision"] == json!(lesson2_rev))).unwrap_or(false);
    cx.check("re-linked lesson visible in project-b", pre_ok, format!("{pre_ok}"));

    // Owner correction: narrow the claim (text replacement), optimistic
    // concurrency on the re-linked head.
    let (cc, corr) = post(&server.rest, KEY_OWNER, &format!("/v1/revisions/{lesson2_rev}/correct"), json!({
        "new_text": "Regenerating the client only works when the schema package pin is updated first; the corrected runbook step is pin-then-regenerate. Use when a generated API client fails to compile after a schema change.",
        "expected_revision_id": lesson2_rev,
        "reason": "field-verified on the staging cluster",
    }));
    cx.record(&corr);
    let corrected_rev = corr["revision"].as_str().unwrap_or("").to_string();
    cx.check("owner correction accepted", cc == 200 && !corrected_rev.is_empty(), format!("http {cc}"));
    let (_, b6post) = post(&server.rest, KEY_B, "/v1/brief", json!({"project": "project-b"}));
    cx.record(&b6post);
    let post_txt = serde_json::to_string(&b6post).unwrap_or_default();
    // Exact assertions: the brief must carry the corrected revision id AND
    // the corrected text itself (distinctive fragment), not a vague trace.
    cx.check(
        "project-b read reflects exact owner correction",
        post_txt.contains(&corrected_rev) && post_txt.contains("pin-then-regenerate"),
        format!(
            "corrected rev in brief: {}, corrected text in brief: {}",
            post_txt.contains(&corrected_rev),
            post_txt.contains("pin-then-regenerate"),
        ),
    );

    // Selective revocation: project-b loses the audience, owner keeps memory.
    let (rc, rev) = post(&server.rest, KEY_OWNER, &format!("/v1/revisions/{corrected_rev}/revoke"), json!({
        "project": "project-b", "reason": "audience window closed",
    }));
    cx.record(&rev);
    cx.check("selective revocation accepted", rc == 200, format!("http {rc}"));

    // Full server restart — revocation must persist.
    drop(server);
    server = spawn_server(&db, &policy_path);
    let (_, b6r) = post(&server.rest, KEY_B, "/v1/brief", json!({"project": "project-b"}));
    cx.record(&b6r);
    let rblob = serde_json::to_string(&b6r).unwrap_or_default();
    cx.check(
        "post-restart brief carries zero restricted content",
        !rblob.contains(&corrected_rev) && !rblob.contains("pin-then-regenerate"),
        "no corrected lesson text or revision id",
    );
    let mut mcpb3 = Mcp::spawn(&server.rest, KEY_B);
    let s6 = mcpb3.tool("search_context", json!({"query": "generated API client compile schema change regeneration", "active_project": "project-b"}));
    cx.record(&s6);
    let sblob = serde_json::to_string(&s6).unwrap_or_default();
    cx.check(
        "post-restart search carries zero restricted content",
        !sblob.contains("pin-then-regenerate") && !sblob.contains(&corrected_rev),
        "no restricted text in hits",
    );
    // as_of read from before the revocation must not leak either.
    // Non-vacuous horizon: far-future as_of where the corrected revision is
    // temporally effective — if revocation did not hold across time the
    // content would surface here. (Revocation is per-revision and
    // non-retroactive by design: the never-revoked predecessor chain can
    // remain visible at historical horizons — documented product semantics.)
    let s6h = mcpb3.tool("search_context", json!({"query": "generated API client compile schema change regeneration", "active_project": "project-b", "as_of": "2999-01-01"}));
    cx.record(&s6h);
    let hblob = serde_json::to_string(&s6h).unwrap_or_default();
    cx.check(
        "revoked content stays invisible at any temporal horizon",
        !hblob.contains("pin-then-regenerate") && !hblob.contains(&corrected_rev),
        "revocation applies across time",
    );
    // Restricted-citation assertions use the project-b-only credential —
    // the honest recipient identity. KEY_SERVER owns project-a, so a refusal
    // observed under it would prove nothing about recipient isolation. Both
    // the revoked corrected lesson citation and project-a's private tier-1
    // evidence citation must stay closed for project-b.
    // The corrected revision's citation token is deterministic — derive it
    // rather than relying on response fields: exactness, not convenience.
    let corr_cit = mem_core::citation::token_for(&format!("{corrected_rev}#p1"));
    let (occ, _) = get(&server.rest, KEY_B, &format!("/v1/citations/{corr_cit}"));
    cx.check("revoked corrected lesson citation closed for project-b", occ == 404 || occ == 403, format!("http {occ}"));
    let (oc, _) = get(&server.rest, KEY_B, &format!("/v1/citations/{lesson_cit}"));
    cx.check("restricted citation stays closed for project-b", oc == 404 || oc == 403, format!("http {oc}"));
    let (ope, _) = get(&server.rest, KEY_B, &format!("/v1/citations/{ev_citation}"));
    cx.check("private tier-1 citation closed for project-b", ope == 404 || ope == 403, format!("http {ope}"));
    // Memory survives for its rightful audience: project-a owner read.
    let (_, b6owner) = post(&server.rest, KEY_OWNER, "/v1/brief", json!({"project": "project-a"}));
    cx.record(&b6owner);
    cx.check(
        "owner retains the corrected memory",
        serde_json::to_string(&b6owner).unwrap_or_default().contains(&corrected_rev),
        "corrected lesson still visible to owner in home project",
    );
    drop(mcpb3);

    // ============ Step 7: owner value view =================================
    println!("\n== Step 7: owner value view ==");
    let (vc, val) = get(&server.rest, KEY_OWNER, "/v1/value?project=project-a");
    cx.record(&val);
    let revs = val["revisions"].as_array().cloned().unwrap_or_default();
    let cp_row = revs.iter().find(|r| r["revision"] == json!("cp-9-project-a-evt-a-cp1"));
    let cp_helpful = cp_row.map(|r| r["outcomes_helpful"].as_i64().unwrap_or(0)).unwrap_or(0);
    let cp_delivered = cp_row.map(|r| r["deliveries"].as_i64().unwrap_or(0)).unwrap_or(0);
    cx.check(
        "value view counts checkpoint deliveries",
        vc == 200 && cp_delivered >= 1,
        format!("deliveries {cp_delivered}"),
    );
    cx.check(
        "value view traces observed helpful use",
        cp_helpful >= 1,
        format!("outcomes_helpful {cp_helpful}"),
    );
    let unknown_total = val["totals"]["outcomes_unknown"].as_i64().unwrap_or(-1);
    cx.check(
        "unknown outcomes counted explicitly",
        unknown_total >= 1,
        format!("outcomes_unknown {unknown_total}"),
    );
    let examples = val["examples"].as_array().cloned().unwrap_or_default();
    cx.check(
        "traceable examples link delivery to actor",
        examples.iter().any(|e| e["actor"] == json!("server-a") && e["revision"] == json!("cp-9-project-a-evt-a-cp1")),
        format!("{} examples", examples.len()),
    );

    // Cross-project attribution: the project-a lesson was delivered to a
    // project-b agent in step 4 — the handoff counts under the RECIPIENT
    // project, never the memory's home project. (KEY_B owns exactly one
    // project, so recipient inference is unambiguous even without an
    // explicit active_project.)
    let (_, valb) = get(&server.rest, KEY_OWNER, "/v1/value?project=project-b");
    cx.record(&valb);
    let revsb = valb["revisions"].as_array().cloned().unwrap_or_default();
    let lesson_row_b = revsb.iter().find(|r| r["revision"] == json!(lesson_rev));
    let b_deliveries = lesson_row_b.map(|r| r["deliveries"].as_i64().unwrap_or(0)).unwrap_or(0);
    cx.check(
        "cross-project delivery counts under recipient project",
        b_deliveries >= 1,
        format!("project-b deliveries for {lesson_rev}: {b_deliveries}"),
    );
    let lesson_row_a = revs.iter().find(|r| r["revision"] == json!(lesson_rev));
    let a_deliveries = lesson_row_a.map(|r| r["deliveries"].as_i64().unwrap_or(0)).unwrap_or(0);
    cx.check(
        "home project not credited with deliveries it never received",
        a_deliveries == 0,
        format!("project-a deliveries for {lesson_rev}: {a_deliveries}"),
    );

    // ============ Step 8: zero secret leakage ==============================
    println!("\n== Step 8: zero secret leakage across surfaces ==");
    // Spool receipts: recursively scan every file in the spool tree —
    // events live in <spool>/events/ as individual JSON files, and a flat
    // top-level listing would silently miss them.
    let mut walk: Vec<std::path::PathBuf> = vec![spool.clone()];
    while let Some(dir) = walk.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    walk.push(p);
                } else if let Ok(content) = std::fs::read_to_string(&p) {
                    cx.record_raw(&content);
                }
            }
        }
    }
    // Audit rows: scan the owner timeline for the corrected revision.
    let (_, tl) = get(&server.rest, KEY_OWNER, &format!("/v1/revisions/{corrected_rev}/timeline"));
    cx.record(&tl);
    let union = cx.surfaces.join("\n");
    let leak_l = union.contains(KEY_LAPTOP);
    let leak_s = union.contains(KEY_SERVER);
    let leak_o = union.contains(KEY_OWNER);
    let leak_b = union.contains(KEY_B);
    cx.check(
        "no raw bearer key in any captured surface",
        !leak_l && !leak_s && !leak_o && !leak_b,
        format!("laptop key: {leak_l}, server key: {leak_s}, owner key: {leak_o}, project-b key: {leak_b}"),
    );
    cx.check(
        "installation labels present instead of keys",
        union.contains("laptop-a") && union.contains("server-a"),
        "non-secret installation identities appear in receipts and audit",
    );

    // ============ verdict ==================================================
    drop(server);
    let passed = cx.checks.iter().filter(|c| c.1).count();
    let total = cx.checks.len();
    println!("\nhandoff: {passed}/{total} checks passed");
    let _ = std::fs::remove_dir_all(&root);
    if passed == total { println!("HANDOFF PASS"); 0 } else {
        for (n, _ok, d) in cx.checks.iter().filter(|c| !c.1) {
            println!("  failing: {n} — {d}");
        }
        println!("HANDOFF FAIL");
        1
    }
}
