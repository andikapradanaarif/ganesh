//! Integration test for atomic tier-2 owner correction (PR #221 review item 4):
//! an owner correction to a lesson immediately changes what POST /v1/brief
//! returns — corrected text surfaced, stale typed fields suppressed — and the
//! metadata update commits in the same transaction as the correction import.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("workspace root")
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("ganesh-t2corr-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmpdir");
    dir
}

struct Server {
    child: Child,
    rest: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.child.kill().ok();
    }
}

fn spawn_server(db: &std::path::Path, policy: &std::path::Path) -> Server {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ganesh-server"))
        .arg("--db").arg(db)
        .arg("--bind").arg("127.0.0.1:0")
        .arg("--policy").arg(policy)
        .current_dir(workspace_root())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).expect("server readiness line");
    let addr = line.trim().strip_prefix("listening ").expect("listening").to_string();
    Server { child, rest: format!("http://{addr}") }
}

fn post_key(rest: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
    let mut req = ureq::post(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set("X-Ganesh-Key", key);
    }
    match req.send_json(body) {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or(json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or(json!({}))),
        Err(e) => (599, json!({"error": format!("{e}")})),
    }
}

const KEY_AGENT: &str = "gk-t2corr-agent-secret";
const KEY_OWNER: &str = "gk-t2corr-owner-secret";

#[test]
fn owner_correction_immediately_updates_brief() {
    let dir = tmpdir("corr");
    let policy = dir.join("policy.json");
    std::fs::write(&policy, serde_json::to_string_pretty(&json!({
        "keys": {
            KEY_AGENT: { "installation": "agent-a", "projects": ["project-a"] },
            KEY_OWNER: { "installation": "owner", "projects": ["project-a"], "owner": true }
        }
    })).unwrap()).unwrap();
    let db = dir.join("t.db");
    let server = spawn_server(&db, &policy);

    // Seed: tier-1 evidence then an observed lesson grounded on it.
    let (es, ev) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-corr-ev", "article_id": "art-corr-ev", "title": "deploy log",
        "project": "project-a", "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
        "text": "The migration deploy ran in production on January first. The integration suite went green after the schema pin update and full regeneration. Verbatim deploy record."
    }));
    assert_eq!(es, 200, "evidence accepted: {ev}");
    let (ls, le) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-corr-l1", "project": "project-a", "category": "task", "scope": "ops",
        "use_when": "Use when the deploy ordering is unclear",
        "check_locally": "check the schema pin first",
        "what_was_tried": "regenerated without the pin update",
        "outcome": "the compile failed until the pin was updated",
        "verification_status": "observed", "supports": ["ev-evt-corr-ev"],
    }));
    assert_eq!(ls, 200, "lesson accepted: {le}");
    let lesson_rev = le["revision"].as_str().expect("lesson revision").to_string();

    // Pre-correction control: brief carries the original typed fields.
    let (_, pre) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let pre_txt = serde_json::to_string(&pre).unwrap();
    assert!(pre_txt.contains("Use when the deploy ordering is unclear"), "pre-correction use_when present: {pre_txt}");

    // Owner correction: new text only, no updated typed fields — the brief
    // must surface corrected_text and must NOT keep serving the contradicted
    // stale typed fields as current truth.
    let corrected_prose = "Corrected runbook: always update the schema pin before regenerating; regeneration alone corrupts the lockfile.";
    let (cs, corr) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "new_text": corrected_prose,
        "expected_revision_id": lesson_rev,
        "reason": "field-verified correction",
    }));
    assert_eq!(cs, 200, "correction accepted: {corr}");

    let (_, post) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let post_txt = serde_json::to_string(&post).unwrap();
    assert!(post_txt.contains("schema pin before regenerating"), "corrected text must surface in brief: {post_txt}");
    // Stale typed fields of the corrected lineage must not be served as if
    // still verified: the original use_when belongs to the superseded head.
    let lessons = post["lessons"].as_array().cloned().unwrap_or_default();
    let corrected_lessons: Vec<&Value> = lessons.iter().filter(|l| l["corrected_text"].is_string()).collect();
    assert!(!corrected_lessons.is_empty(), "corrected lesson carries corrected_text projection: {post_txt}");
    // The stale pre-correction trigger must not be served anywhere in the
    // corrected brief: the lineage's only head is the corrected revision,
    // and serving contradicted prose alongside it is exactly the failure
    // this fix exists to prevent.
    assert!(!post_txt.contains("Use when the deploy ordering is unclear"),
        "stale pre-correction use_when must be absent from the brief: {post_txt}");
    assert!(post_txt.contains("typed_fields_stale"), "staleness must be explicit, not silent: {post_txt}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn owner_correction_with_tier2_update_replaces_typed_fields() {
    let dir = tmpdir("upd");
    let policy = dir.join("policy.json");
    std::fs::write(&policy, serde_json::to_string_pretty(&json!({
        "keys": {
            KEY_AGENT: { "installation": "agent-a", "projects": ["project-a"] },
            KEY_OWNER: { "installation": "owner", "projects": ["project-a"], "owner": true }
        }
    })).unwrap()).unwrap();
    let db = dir.join("t.db");
    let server = spawn_server(&db, &policy);

    let (es, _) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-upd-ev", "article_id": "art-upd-ev", "title": "deploy log",
        "project": "project-a", "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
        "text": "The migration deploy ran in production. The integration suite went green after the pin update. Verbatim record."
    }));
    assert_eq!(es, 200);
    let (ls, le) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-upd-l1", "project": "project-a", "category": "task", "scope": "ops",
        "use_when": "Use when the pin ordering is unclear",
        "check_locally": "check pin",
        "what_was_tried": "regenerated first",
        "outcome": "failed",
        "verification_status": "observed", "supports": ["ev-evt-upd-ev"],
    }));
    assert_eq!(ls, 200);
    let lesson_rev = le["revision"].as_str().expect("revision").to_string();

    // Correction WITH tier2_update: typed fields are explicitly replaced.
    let (cs, corr) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "new_text": "Regeneration only works pin-first.",
        "expected_revision_id": lesson_rev,
        "reason": "correction with typed update",
        "tier2_update": { "use_when": "Use when regeneration corrupts the lockfile" }
    }));
    assert_eq!(cs, 200, "correction accepted: {corr}");

    let (_, post) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let post_txt = serde_json::to_string(&post).unwrap();
    assert!(post_txt.contains("Use when regeneration corrupts the lockfile"),
        "updated typed field must surface in brief: {post_txt}");

    // Double correction: text-only first (corrected_text fallback engages),
    // then a typed update — the curated typed projection must win over the
    // stale corrected-text fallback rather than being shadowed by it.
    let rev_now = corr["revision"].as_str().expect("correction revision").to_string();
    let (cs2, corr2) = post_key(&server.rest, &format!("/v1/revisions/{rev_now}/correct"), KEY_OWNER, json!({
        "new_text": "Prose-only correction round two.",
        "expected_revision_id": rev_now,
        "reason": "text-only second round",
    }));
    assert_eq!(cs2, 200, "second correction accepted: {corr2}");
    let rev_third_base = corr2["revision"].as_str().expect("second revision").to_string();
    let (_, mid) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    assert!(serde_json::to_string(&mid).unwrap().contains("typed_fields_stale"),
        "text-only correction engages the fallback: {}", serde_json::to_string(&mid).unwrap());
    let (cs3, corr3) = post_key(&server.rest, &format!("/v1/revisions/{rev_third_base}/correct"), KEY_OWNER, json!({
        "expected_revision_id": rev_third_base,
        "reason": "typed curation after text-only round",
        "tier2_update": { "use_when": "Use when typed curation is restored" }
    }));
    assert_eq!(cs3, 200, "third correction accepted: {corr3}");
    let (_, fin) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let fin_txt = serde_json::to_string(&fin).unwrap();
    assert!(fin_txt.contains("Use when typed curation is restored"),
        "typed curation must win over the stale corrected-text fallback: {fin_txt}");
    assert!(!fin_txt.contains("typed_fields_stale"),
        "fallback marker must clear once typed state is curated: {fin_txt}");
    let _ = std::fs::remove_dir_all(&dir);
}
