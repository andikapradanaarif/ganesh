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
    let dir = std::env::temp_dir().join(format!("mem-t2corr-{tag}-{}-{nanos}", std::process::id()));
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_mem-server"))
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
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    match req.send_json(body) {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or(json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or(json!({}))),
        Err(e) => (599, json!({"error": format!("{e}")})),
    }
}


fn get_key(rest: &str, path: &str, key: &str) -> (u16, Value) {
    let mut req = ureq::get(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    match req.call() {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or(json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or(json!({}))),
        Err(e) => (599, json!({"error": format!("{e}")})),
    }
}

const KEY_AGENT: &str = "gk-t2corr-agent-secret";
const KEY_OWNER: &str = "gk-t2corr-owner-secret";

#[test]
fn tier2_http_write_rejects_revision_separator_and_control_chars() {
    let dir = tmpdir("invalid-revision");
    let policy = dir.join("policy.json");
    let projects = ["bad#project", "bad\nproject", "bad\tproject"];
    std::fs::write(&policy, serde_json::to_string_pretty(&json!({
        "keys": {
            KEY_AGENT: { "installation": "agent-a", "projects": projects }
        }
    })).unwrap()).unwrap();
    let db = dir.join("t.db");
    let server = spawn_server(&db, &policy);

    for (i, project) in projects.iter().enumerate() {
        let (status, resp) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
            "event_id": format!("evt-invalid-{i}"), "article_id": format!("art-invalid-{i}"), "title": "boundary log",
            "project": project, "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
            "text": "Boundary validation text for a revision identity rejection."
        }));
        assert_eq!(status, 400, "invalid composed revision identity must be a write validation failure: {resp}");
        assert_eq!(resp["error_kind"], json!("validation"), "invalid caller-controlled identity is permanent byte-state: {resp}");
        assert!(resp["error"].as_str().unwrap_or_default().contains("invalid revision id"), "unexpected error: {resp}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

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
        "verification_status": "observed", "supports": ["ev-9-project-a-evt-corr-ev"],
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
        "verification_status": "observed", "supports": ["ev-9-project-a-evt-upd-ev"],
    }));
    assert_eq!(ls, 200);
    let lesson_rev = le["revision"].as_str().expect("revision").to_string();

    // Correction with tier2_update only: typed fields are explicitly
    // replaced (combining new_text with tier2_update is invalid input).
    let (cs, corr) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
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
    // A hollowing-out curation is refused: after a text-only round cleared
    // typed state, partial restoration would produce a malformed lesson.
    let (cs_bad, _) = post_key(&server.rest, &format!("/v1/revisions/{rev_third_base}/correct"), KEY_OWNER, json!({
        "expected_revision_id": rev_third_base,
        "reason": "incomplete curation must fail",
        "tier2_update": { "use_when": "Use when typed curation is restored" }
    }));
    assert_eq!(cs_bad, 400, "partial curation of a cleared record must be rejected");
    // Complete typed restoration is accepted — the honest owner workflow.
    let (cs3, corr3) = post_key(&server.rest, &format!("/v1/revisions/{rev_third_base}/correct"), KEY_OWNER, json!({
        "expected_revision_id": rev_third_base,
        "reason": "typed curation after text-only round",
        "tier2_update": {
            "use_when": "Use when typed curation is restored",
            "check_locally": "check restored condition",
            "what_was_tried": "restored attempt",
            "outcome": "restored outcome"
        }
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

const KEY_AONLY: &str = "gk-t2corr-aonly-secret";
const KEY_BONLY: &str = "gk-t2corr-bonly-secret";

fn spawn_three_key_server(dir: &std::path::Path) -> Server {
    let policy = dir.join("policy.json");
    std::fs::write(&policy, serde_json::to_string_pretty(&json!({
        "keys": {
            KEY_AGENT: { "installation": "agent-a", "projects": ["project-a"], "publish_targets": ["project-b"] },
            KEY_AONLY: { "installation": "agent-aonly", "projects": ["project-a"] },
            KEY_BONLY: { "installation": "agent-bonly", "projects": ["project-b"] },
            KEY_OWNER: { "installation": "owner", "projects": ["project-a", "project-b"], "owner": true }
        }
    })).unwrap()).unwrap();
    let db = dir.join("t.db");
    spawn_server(&db, &policy)
}

#[test]
fn tier2_update_only_correction_updates_brief_search_and_citation() {
    // HIGH #3 regression: typed-metadata curation must re-render the passage
    // text so brief, search and citation all project the same typed state —
    // including verification_status column sync.
    let dir = tmpdir("rerender");
    let server = spawn_three_key_server(&dir);
    let (es, _) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-rr-ev", "article_id": "art-rr-ev", "title": "deploy log",
        "project": "project-a", "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
        "text": "The migration deploy ran in production. The integration suite went green after the pin update. Verbatim record."
    }));
    assert_eq!(es, 200);
    let (ls, le) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-rr-l1", "project": "project-a", "category": "task", "scope": "ops",
        "use_when": "Use when the zorblock ordering is unclear",
        "check_locally": "check the zorblock pin",
        "what_was_tried": "regenerated without zorblock",
        "outcome": "failed until zorblock updated",
        "verification_status": "proposed", "supports": ["ev-9-project-a-evt-rr-ev"],
    }));
    assert_eq!(ls, 200);
    let lesson_rev = le["revision"].as_str().expect("revision").to_string();

    // typed curation: new use_when with distinctive token, no new_text,
    // plus verification_status update.
    let (cs, corr) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson_rev,
        "reason": "typed curation",
        "tier2_update": {
            "use_when": "Use when quazzleplex compilation fails after schema change",
            "verification_status": "observed"
        }
    }));
    assert_eq!(cs, 200, "curation accepted: {corr}");
    let corrected_rev = corr["revision"].as_str().expect("corrected revision").to_string();

    // brief: updated use_when AND synced verification_status
    let (_, brief) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let btxt = serde_json::to_string(&brief).unwrap();
    assert!(btxt.contains("quazzleplex"), "brief must carry the curated trigger: {btxt}");
    let lessons = brief["lessons"].as_array().cloned().unwrap_or_default();
    let cur = lessons.iter().find(|l| l["revision"].as_str().unwrap_or("") == corrected_rev);
    assert!(cur.is_some(), "corrected lesson in brief: {btxt}");
    assert_eq!(cur.unwrap()["verification_status"], "observed", "verification_status column synced: {}", cur.unwrap());

    // search: the re-rendered passage text must be what search indexes —
    // the curated token is findable, the stale one is gone from the live head.
    let (_, search) = post_key(&server.rest, "/v1/search", KEY_OWNER, json!({
        "query": "quazzleplex compilation schema change", "project": "project-a", "include_debug": true
    }));
    let stxt = serde_json::to_string(&search).unwrap();
    assert!(stxt.contains(&corrected_rev), "corrected revision must be retrievable by curated content: {stxt}");

    // citation: opening the corrected revision's citation shows re-rendered text
    let cit = {
        let token = mem_core::citation::token_for(&format!("{corrected_rev}#p1"));
        let (st, body) = get_key(&server.rest, &format!("/v1/citations/{token}"), KEY_OWNER);
        assert_eq!(st, 200, "citation opens: {st} {body}");
        serde_json::to_string(&body).unwrap()
    };
    assert!(cit.contains("quazzleplex"), "citation must carry re-rendered text: {cit}");
    assert!(!cit.contains("zorblock ordering is unclear"), "stale typed text must not survive in citation: {cit}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn publish_targets_enforced_on_audience() {
    // HIGH #5 regression: a project-a-only key without publish_targets cannot
    // publish to public or an unapproved project; the key WITH publish_targets
    // can publish to the approved target.
    let dir = tmpdir("pubtargets");
    let server = spawn_three_key_server(&dir);
    let (es, _) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-pt-ev", "article_id": "art-pt-ev", "title": "deploy log",
        "project": "project-a", "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
        "text": "The migration deploy ran in production. The integration suite went green after the pin update. Verbatim record."
    }));
    assert_eq!(es, 200);
    let lesson = |event: &str, audience: Value| json!({
        "event_id": event, "project": "project-a", "audience": audience,
        "category": "task", "scope": "ops",
        "use_when": "Use when testing publish targets",
        "check_locally": "check", "what_was_tried": "tried", "outcome": "outcome",
        "verification_status": "observed", "supports": ["ev-9-project-a-evt-pt-ev"],
    });
    // KEY_AONLY (no publish_targets): public and project-c both rejected
    let (s1, _) = post_key(&server.rest, "/v1/lessons", KEY_AONLY, lesson("evt-pt-pub", json!(["public"])));
    assert!(s1 == 403 || s1 == 400, "publish to public rejected for unapproved key: {s1}");
    let (s2, _) = post_key(&server.rest, "/v1/lessons", KEY_AONLY, lesson("evt-pt-pc", json!(["project-c"])));
    assert!(s2 == 403 || s2 == 400, "publish to project-c rejected for unapproved key: {s2}");
    // KEY_AGENT has publish_targets ["project-b"]: approved target passes,
    // unapproved target still fails.
    let (s3, _) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, lesson("evt-pt-pb", json!(["project-b"])));
    assert_eq!(s3, 200, "approved publish target accepted");
    let (s4, _) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, lesson("evt-pt-pc2", json!(["project-c"])));
    assert!(s4 == 403 || s4 == 400, "unapproved target rejected even for key with publish_targets: {s4}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_validation_errors_are_oracle_free() {
    // HIGH/MED #6 regression: nonexistent revision vs private cross-project
    // revision produce IDENTICAL status and message.
    let dir = tmpdir("oracle");
    let server = spawn_three_key_server(&dir);
    // private evidence in project-a (invisible to KEY_BONLY)
    let (es, ev) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-or-ev", "article_id": "art-or-ev", "title": "private deploy log",
        "project": "project-a", "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
        "text": "Private project-a deploy record. The integration suite went green after the pin update. Verbatim."
    }));
    assert_eq!(es, 200);
    let private_rev = ev["revision"].as_str().expect("evidence revision").to_string();
    // project-b writer references (a) nonexistent support, (b) private project-a support
    let lesson = |event: &str, sup: &str| json!({
        "event_id": event, "project": "project-b", "category": "task", "scope": "ops",
        "use_when": "Use when testing oracle freedom", "check_locally": "check",
        "what_was_tried": "tried", "outcome": "outcome",
        "verification_status": "observed", "supports": [sup],
    });
    let (st_non, body_non) = post_key(&server.rest, "/v1/lessons", KEY_BONLY, lesson("evt-or-non", "ev-does-not-exist"));
    let (st_priv, body_priv) = post_key(&server.rest, "/v1/lessons", KEY_BONLY, lesson("evt-or-priv", &private_rev));
    assert_eq!(st_non, st_priv, "identical status for nonexistent vs private: {st_non} vs {st_priv}");
    // The uniform opaque template embeds only the caller-supplied id itself —
    // nothing about existence, visibility or ownership. Both cases produce
    // exactly that template, so the response cannot distinguish why the
    // target is unusable.
    assert_eq!(body_non["error"].as_str().unwrap_or(""), "support ev-does-not-exist is not usable", "opaque template: {:?}", body_non["error"]);
    assert_eq!(body_priv["error"].as_str().unwrap_or(""), format!("support {private_rev} is not usable"), "opaque template: {:?}", body_priv["error"]);
    // same for supersedes targets
    let cp = |event: &str, target: &str| json!({
        "event_id": event, "project": "project-b", "objective": "test",
        "verification_status": "proposed", "supports": [], "supersedes": target,
    });
    let (st_non2, body_non2) = post_key(&server.rest, "/v1/checkpoints", KEY_BONLY, cp("evt-or-cpn", "cp-does-not-exist"));
    let (st_priv2, body_priv2) = post_key(&server.rest, "/v1/checkpoints", KEY_BONLY, cp("evt-or-cpp", &private_rev));
    assert_eq!(st_non2, st_priv2, "supersedes oracle: identical status");
    assert!(body_non2["error"].as_str().unwrap_or("").starts_with("supersedes target cp-does-not-exist is not usable"), "opaque template: {:?}", body_non2["error"]);
    assert_eq!(body_priv2["error"].as_str().unwrap_or(""), format!("supersedes target {private_rev} is not usable"), "opaque template: {:?}", body_priv2["error"]);
    let _ = std::fs::remove_dir_all(&dir);
}

fn seed_observed_lesson(rest: &str, tag: &str) -> String {
    let (es, _) = post_key(rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": format!("evt-x{tag}-ev"), "article_id": format!("art-x{tag}"), "title": "deploy log",
        "project": "project-a", "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
        "text": "The migration deploy ran in production. The integration suite went green after the pin update. Verbatim record."
    }));
    assert_eq!(es, 200);
    let (ls, le) = post_key(rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": format!("evt-x{tag}-l"), "project": "project-a", "category": "task", "scope": "ops",
        "use_when": format!("Use when testing polish item {tag}"),
        "check_locally": "check", "what_was_tried": "tried", "outcome": "outcome",
        "verification_status": "observed", "supports": [format!("ev-9-project-a-evt-x{tag}-ev")],
    }));
    assert_eq!(ls, 200);
    le["revision"].as_str().expect("lesson revision").to_string()
}

#[test]
fn text_only_correction_drops_verification_to_unverified() {
    // Polish #3: rewriting freeform prose must never inherit the typed
    // record's "observed" stamp — the new text is unverified until curated.
    let dir = tmpdir("unverified");
    let server = spawn_three_key_server(&dir);
    let lesson_rev = seed_observed_lesson(&server.rest, "uv");
    let (cs, corr) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson_rev,
        "new_text": "Rewritten freeform guidance that has not been re-verified.",
        "reason": "prose rewrite"
    }));
    assert_eq!(cs, 200, "correction accepted: {corr}");
    let corrected = corr["revision"].as_str().expect("corrected revision").to_string();
    let (_, brief) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let lessons = brief["lessons"].as_array().cloned().unwrap_or_default();
    let cur = lessons.iter().find(|l| l["revision"].as_str().unwrap_or("") == corrected)
        .unwrap_or_else(|| panic!("corrected lesson in brief: {lessons:?}"));
    assert_eq!(cur["verification_status"], "unverified", "text-only correction must not stamp observed: {}", cur);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn correction_preserves_original_event_time() {
    // Polish #5: correcting an older checkpoint must not jump it ahead of
    // today's active work — occurred_at carries through the correction.
    let dir = tmpdir("carrytime");
    let server = spawn_three_key_server(&dir);
    let (es, _) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-ct-ev", "article_id": "art-ct", "title": "deploy log",
        "project": "project-a", "scope": "", "source_type": "log", "occurred_at": "2026-01-01",
        "text": "The migration deploy ran in production. The integration suite went green after the pin update. Verbatim record."
    }));
    assert_eq!(es, 200);
    let mkcp = |event: &str, obj: &str, occ: &str| json!({
        "event_id": event, "project": "project-a", "objective": obj,
        "verification_status": "proposed", "supports": ["ev-9-project-a-evt-ct-ev"], "occurred_at": occ,
    });
    let (s1, b1) = post_key(&server.rest, "/v1/checkpoints", KEY_AGENT, mkcp("evt-ct-old", "older work item", "2026-01-10T08:00:00Z"));
    assert_eq!(s1, 200);
    let old_rev = b1["revision"].as_str().expect("rev").to_string();
    // newer checkpoint written after — today's active work
    let (s2, _) = post_key(&server.rest, "/v1/checkpoints", KEY_AGENT, mkcp("evt-ct-new", "todays active work", "2026-12-01T08:00:00Z"));
    assert_eq!(s2, 200);
    // owner corrects a typo in the OLD checkpoint
    let (cs, corr) = post_key(&server.rest, &format!("/v1/revisions/{old_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": old_rev,
        "new_text": "objective: older work item (typo fixed)\nstatus: proposed",
        "reason": "typo fix"
    }));
    assert_eq!(cs, 200, "correction accepted: {corr}");
    let corrected = corr["revision"].as_str().expect("corrected").to_string();
    let (_, brief) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let cps = brief["checkpoints"].as_array().cloned().unwrap_or_default();
    let pos_new = cps.iter().position(|c| c["revision"].as_str().unwrap_or("") == "cp-9-project-a-evt-ct-new");
    let pos_corr = cps.iter().position(|c| c["revision"].as_str().unwrap_or("") == corrected);
    assert!(pos_new.is_some() && pos_corr.is_some(), "both in brief: {cps:?}");
    assert!(pos_new.unwrap() < pos_corr.unwrap(),
        "corrected old checkpoint must keep its original chronology behind today's work: {cps:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn correction_rejects_mixed_and_unknown_update_shapes() {
    // Polish #6: new_text + tier2_update together → 400; unknown curatable
    // keys → 400.
    let dir = tmpdir("updvalid");
    let server = spawn_three_key_server(&dir);
    let lesson_rev = seed_observed_lesson(&server.rest, "mx");
    let (cs, body) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson_rev,
        "new_text": "freeform rewrite",
        "tier2_update": { "use_when": "Use when mixed" },
        "reason": "mixed correction must fail"
    }));
    assert_eq!(cs, 400, "mixed correction rejected: {body}");
    let (cs2, body2) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson_rev,
        "tier2_update": { "no_such_field": "dead state" },
        "reason": "unknown key must fail"
    }));
    assert_eq!(cs2, 400, "unknown curatable key rejected: {body2}");
    // category curation is a known key and syncs to its column
    let (cs3, corr3) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson_rev,
        "tier2_update": { "category": "environment" },
        "reason": "category curation"
    }));
    assert_eq!(cs3, 200, "category curation accepted: {corr3}");
    let corrected = corr3["revision"].as_str().expect("rev").to_string();
    let (_, brief) = post_key(&server.rest, "/v1/brief", KEY_OWNER, json!({"project": "project-a"}));
    let lessons = brief["lessons"].as_array().cloned().unwrap_or_default();
    let cur = lessons.iter().find(|l| l["revision"].as_str().unwrap_or("") == corrected).expect("in brief");
    assert_eq!(cur["category"], "environment", "category column synced: {cur}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn curation_rejects_dead_scope_nontier2_bad_category_passive_trigger_and_nonstring() {
    // Fourth-round defect battery:
    //  1. scope is not curatable (narrow_scope is the scope dimension)
    //  2. tier2_update on a non-tier-2 revision is a 400, not a silent no-op
    //  3. category vocabulary + imperative trigger enforced in curation
    //  4. non-string typed values rejected (string-or-null only)
    let dir = tmpdir("defects4");
    let server = spawn_three_key_server(&dir);
    let lesson_rev = seed_observed_lesson(&server.rest, "d4");
    let correct = |rev: &str, update: Value| post_key(&server.rest, &format!("/v1/revisions/{rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": rev, "tier2_update": update, "reason": "defect probe",
    }));

    let (s, b) = correct(&lesson_rev, json!({"scope": "production"}));
    assert_eq!(s, 400, "scope curation rejected: {b}");
    let (s, b) = correct(&lesson_rev, json!({"category": "total-nonsense"}));
    assert_eq!(s, 400, "bad category rejected: {b}");
    let (s, b) = correct(&lesson_rev, json!({"use_when": "generated clients sometimes break"}));
    assert_eq!(s, 400, "passive trigger rejected: {b}");
    let (s, b) = correct(&lesson_rev, json!({"outcome": ["array-instead-of-string"]}));
    assert_eq!(s, 400, "non-string value rejected: {b}");
    // null deletes remain valid curation
    let (s, b) = correct(&lesson_rev, json!({"check_locally": null, "what_was_tried": null, "outcome": null, "use_when": null}));
    assert_eq!(s, 400, "hollowing-out still rejected even with nulls: {b}");

    // tier2_update against tier-1 evidence: 400, no silent no-op
    let (s, b) = correct("ev-9-project-a-evt-xd4-ev", json!({"use_when": "Use when x"}));
    assert_eq!(s, 400, "tier2_update on tier-1 rejected: {b}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_object_tier2_update_rejected() {
    // Fifth-round defect: array/string-shaped tier2_update must not silently
    // no-op with a success receipt.
    let dir = tmpdir("nonobj");
    let server = spawn_three_key_server(&dir);
    let lesson_rev = seed_observed_lesson(&server.rest, "no");
    for bad in [json!(["not", "an", "object"]), json!("a string")] {
        let (s, b) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
            "expected_revision_id": lesson_rev, "tier2_update": bad, "reason": "shape probe",
        }));
        assert_eq!(s, 400, "non-object tier2_update rejected: {b}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oversized_correction_text_rejected_for_tier2() {
    // Sixth-round MED: the correction path is a write boundary — caps that
    // write time enforces must hold here, or oversized corrected memory
    // silently vanishes from briefs while serving in search.
    let dir = tmpdir("capcorr");
    let server = spawn_three_key_server(&dir);
    let lesson_rev = seed_observed_lesson(&server.rest, "cap");
    let big = "word ".repeat(500); // 2500 bytes — over the 1200 body cap
    let (s, b) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson_rev, "new_text": big, "reason": "oversized correction probe",
    }));
    assert_eq!(s, 400, "oversized tier-2 correction rejected: {b}");
    let (s2, b2) = post_key(&server.rest, &format!("/v1/revisions/{lesson_rev}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson_rev, "new_text": "concise corrected prose", "reason": "in-cap correction",
    }));
    assert_eq!(s2, 200, "in-cap correction accepted: {b2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn error_kind_classification_distinguishes_transient_from_permanent() {
    // Contractual classification: ordering-transient failures (support or
    // supersede target not yet captured) are grounding and retry forever;
    // byte-state failures — including cross-project article conflicts, which
    // no flush ordering can resolve — are validation and dead-letter.
    let dir = tmpdir("errkind");
    let server = spawn_three_key_server(&dir);
    // support not yet captured: grounding
    let (s, b) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-ek-l", "project": "project-a", "category": "task", "scope": "probe",
        "use_when": "Use when probing", "check_locally": "probe", "what_was_tried": "probe",
        "outcome": "probe", "verification_status": "observed",
        "supports": ["ev-9-project-a-evt-absent"]
    }));
    assert_eq!(s, 400);
    assert_eq!(b["error_kind"].as_str().unwrap_or(""), "grounding", "missing support is ordering-transient: {b}");
    // cross-project article conflict: validation (permanent, dead-letters)
    post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-ek-e1", "project": "project-a", "article_id": "art-ek-shared",
        "title": "t", "occurred_at": "2026-01-01", "text": "verbatim probe text"
    }));
    let (s2, b2) = post_key(&server.rest, "/v1/evidence", KEY_BONLY, json!({
        "event_id": "evt-ek-e2", "project": "project-b", "article_id": "art-ek-shared",
        "title": "t", "occurred_at": "2026-01-01", "text": "cross-project squat probe"
    }));
    assert_eq!(s2, 400);
    assert_eq!(b2["error_kind"].as_str().unwrap_or(""), "validation", "article conflict is permanent byte-state: {b2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scope_ineligible_support_is_permanent_validation_not_transient_grounding() {
    // Round-7 finding: a support that exists, is visible and is alive in
    // the broad read but fails the dependent's declared scope is BYTE-state
    // — the support's scope never changes — so it must classify validation
    // (dead-letter, operator-visible) rather than grounding (retry forever,
    // permanent limbo).
    let dir = tmpdir("scopelimbo");
    let server = spawn_three_key_server(&dir);
    // Evidence scoped "personal" is alive in the broad read.
    let (es, eb) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
        "event_id": "evt-sl-e", "project": "project-a", "article_id": "art-sl",
        "title": "t", "occurred_at": "2026-01-01", "text": "scoped evidence text", "scope": "personal"
    }));
    assert_eq!(es, 200, "scoped evidence accepted: {eb}");
    let sup = eb["revision"].as_str().unwrap().to_string();
    // A lesson declaring scope "s" citing it: permanent validation failure.
    let (s, b) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-sl-l", "project": "project-a", "category": "task", "scope": "s",
        "use_when": "Use when probing", "check_locally": "probe", "what_was_tried": "probe",
        "outcome": "probe", "verification_status": "proposed",
        "supports": [sup.clone()]
    }));
    assert_eq!(s, 400);
    assert_eq!(b["error_kind"].as_str().unwrap_or(""), "validation", "scope-ineligibility is permanent byte-state: {b}");
    assert!(b["error"].as_str().unwrap_or("").contains("not eligible in dependent scope"), "names the real cause: {b}");
    // Controls: empty scope is universal; exact and case-insensitive matches accept.
    for (ev_scope, label) in [("", "empty-universal"), ("s", "exact-match"), ("S", "case-insensitive")] {
        let (es2, eb2) = post_key(&server.rest, "/v1/evidence", KEY_AGENT, json!({
            "event_id": format!("evt-sl-e-{label}"), "project": "project-a", "article_id": format!("art-sl-{label}"),
            "title": "t", "occurred_at": "2026-01-01", "text": format!("text {label}"), "scope": ev_scope
        }));
        assert_eq!(es2, 200, "{label} evidence accepted: {eb2}");
        let sup2 = eb2["revision"].as_str().unwrap().to_string();
        let (s2, b2) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
            "event_id": format!("evt-sl-l-{label}"), "project": "project-a", "category": "task", "scope": "s",
            "use_when": "Use when probing", "check_locally": "probe", "what_was_tried": "probe",
            "outcome": "probe", "verification_status": "proposed",
            "supports": [sup2]
        }));
        assert_eq!(s2, 200, "{label}: compatible scope accepted: {b2}");
    }
    // Ordering-transient control: a genuinely missing support is still grounding.
    let (s3, b3) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-sl-missing", "project": "project-a", "category": "task", "scope": "s",
        "use_when": "Use when probing", "check_locally": "probe", "what_was_tried": "probe",
        "outcome": "probe", "verification_status": "proposed",
        "supports": ["ev-9-project-a-evt-never-captured"]
    }));
    assert_eq!(s3, 400);
    assert_eq!(b3["error_kind"].as_str().unwrap_or(""), "grounding", "missing support stays ordering-transient: {b3}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Seed observed tier-1 evidence and return its revision.
fn seed_evidence(rest: &str, key: &str, event: &str, project: &str, text: &str) -> String {
    let (s, b) = post_key(rest, "/v1/evidence", key, json!({
        "event_id": event, "project": project, "article_id": format!("art-{project}-{event}"),
        "title": "seed evidence", "occurred_at": "2026-01-01", "text": text,
    }));
    assert_eq!(s, 200, "evidence seed: {b}");
    b["revision"].as_str().unwrap().to_string()
}

#[test]
fn cross_project_delivery_attributes_to_recipient_project() {
    // F3: a project-a lesson delivered to a project-b agent must count as a
    // project-b handoff in the value view — never as a delivery project-a
    // "received" (it didn't).
    let dir = tmpdir("attrib");
    let server = spawn_three_key_server(&dir);
    let ev = seed_evidence(&server.rest, KEY_AGENT, "evt-at-ev", "project-a", "backing evidence verbatim text");
    let (s, b) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-at-l", "project": "project-a", "audience": ["project-b"],
        "category": "task", "scope": "probe", "use_when": "Use when attribution probes run", "check_locally": "probe",
        "what_was_tried": "probe", "outcome": "probe", "verification_status": "observed",
        "supports": [ev]
    }));
    assert_eq!(s, 200, "cross-project lesson: {b}");
    // project-b agent searches, attesting their active context
    let (ss, sb) = post_key(&server.rest, "/v1/search", KEY_BONLY, json!({
        "query": "attribution probes", "active_project": "project-b"
    }));
    assert_eq!(ss, 200, "search: {sb}");
    assert!(serde_json::to_string(&sb).unwrap().contains("ls-9-project-a-evt-at-l"), "lesson delivered");
    // active_project outside the credential's owned projects is a loud 400
    let (bs, _) = post_key(&server.rest, "/v1/search", KEY_BONLY, json!({
        "query": "attribution probes", "active_project": "project-a"
    }));
    assert_eq!(bs, 400, "unowned active_project rejected");
    // owner value view: the delivery counts under project-b, not project-a
    let (_, vb) = get_key(&server.rest, "/v1/value?project=project-b", KEY_OWNER);
    assert!(serde_json::to_string(&vb).unwrap().contains("ls-9-project-a-evt-at-l"),
        "project-b value view counts the handoff: {vb}");
    let (_, va) = get_key(&server.rest, "/v1/value?project=project-a", KEY_OWNER);
    let va_s = serde_json::to_string(&va).unwrap();
    assert!(!va_s.contains("ls-9-project-a-evt-at-l"),
        "project-a never received this delivery: {va_s}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn correction_cannot_strip_mandatory_grounding() {
    // F4: owner corrections re-prove the write-time grounding invariant —
    // clearing supports on an observed or cross-project record is rejected,
    // and replacement links must exist, be tier-1 and home-visible.
    let dir = tmpdir("groundcorr");
    let server = spawn_three_key_server(&dir);
    let ev = seed_evidence(&server.rest, KEY_AGENT, "evt-gc-ev", "project-a", "private backing evidence verbatim");
    let (s, b) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-gc-l", "project": "project-a", "audience": ["project-b"],
        "category": "task", "scope": "probe", "use_when": "Use when grounding probes run", "check_locally": "probe",
        "what_was_tried": "probe", "outcome": "probe", "verification_status": "observed",
        "supports": [ev]
    }));
    assert_eq!(s, 200);
    let lesson = b["revision"].as_str().unwrap().to_string();
    // clearing supports on a cross-project record: rejected
    let (cs, cb) = post_key(&server.rest, &format!("/v1/revisions/{lesson}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson, "new_text": "corrected prose", "supports": [],
        "reason": "strip grounding probe",
    }));
    assert_eq!(cs, 400, "ungrounding correction rejected: {cb}");
    // replacement with a dangling reference: rejected
    let (cs2, _) = post_key(&server.rest, &format!("/v1/revisions/{lesson}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson, "new_text": "corrected prose", "supports": ["ev-9-project-a-evt-nonexistent"],
        "reason": "dangling support probe",
    }));
    assert_eq!(cs2, 400, "dangling replacement rejected");
    // legitimate correction with inherited supports: accepted
    let (cs3, _) = post_key(&server.rest, &format!("/v1/revisions/{lesson}/correct"), KEY_OWNER, json!({
        "expected_revision_id": lesson, "new_text": "corrected prose", "reason": "honest correction",
    }));
    assert_eq!(cs3, 200, "correction with inherited supports accepted");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn outcome_reporting_requires_recognized_credential_and_ownership() {
    // F5: outcome reporting is a telemetry mutation — anonymous writes are
    // rejected, and the recorded project must be owned by the credential.
    let dir = tmpdir("outc");
    let server = spawn_three_key_server(&dir);
    let ev = seed_evidence(&server.rest, KEY_AGENT, "evt-oc-ev", "project-a", "outcome probe evidence verbatim");
    // anonymous: 401
    let (as_, _) = post_key(&server.rest, "/v1/events/use", "", json!({
        "revision": ev, "project": "project-a", "outcome": "helpful",
    }));
    assert_eq!(as_, 401, "anonymous outcome rejected");
    // unrecognized key: 401
    let (us, _) = post_key(&server.rest, "/v1/events/use", "gk-nonexistent-key", json!({
        "revision": ev, "project": "project-a", "outcome": "helpful",
    }));
    assert_eq!(us, 401, "unrecognized credential rejected");
    // project the credential does not own: 403
    let (ns, _) = post_key(&server.rest, "/v1/events/use", KEY_BONLY, json!({
        "revision": ev, "project": "project-a", "outcome": "helpful",
    }));
    assert_eq!(ns, 403, "non-owned project rejected");
    // legitimate: owned project + visible revision → 200
    let (gs, gb) = post_key(&server.rest, "/v1/events/use", KEY_AGENT, json!({
        "revision": ev, "project": "project-a", "outcome": "helpful",
    }));
    assert_eq!(gs, 200, "legitimate outcome recorded: {gb}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn owner_correction_retires_independent_agent_positions_in_brief() {
    // MED end-to-end: agent lesson, owner correction (authority 1), then an
    // UNLINKED contradictory agent lesson with the same claim key. The brief
    // must surface the owner's position alone — strictly-lower independent
    // positions retire.
    let dir = tmpdir("claimres");
    let server = spawn_three_key_server(&dir);
    let (s, b) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-cr-l1", "project": "project-a", "category": "task", "scope": "ops",
        "use_when": "Use when deploying — agent position", "check_locally": "probe",
        "what_was_tried": "probe", "outcome": "probe", "verification_status": "proposed",
        "claim_key": "deploy-policy",
    }));
    assert_eq!(s, 200, "l1: {b}");
    let l1 = b["revision"].as_str().unwrap().to_string();
    let (cs, cb) = post_key(&server.rest, &format!("/v1/revisions/{l1}/correct"), KEY_OWNER, json!({
        "expected_revision_id": l1, "new_text": "owner-corrected deploy policy", "reason": "authoritative correction",
    }));
    assert_eq!(cs, 200, "correction: {cb}");
    // unlinked contradictory agent lesson, same claim key — no supersession
    // link, so supersession validation cannot see the attack
    let (s2, b2) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-cr-l2", "project": "project-a", "category": "task", "scope": "ops",
        "use_when": "Use when deploying — contradictory agent position", "check_locally": "probe",
        "what_was_tried": "probe", "outcome": "probe", "verification_status": "proposed",
        "claim_key": "deploy-policy",
    }));
    assert_eq!(s2, 200, "l2 accepted (it is not invalid per se): {b2}");
    let (bs, bb) = post_key(&server.rest, "/v1/brief", KEY_AGENT, json!({"project": "project-a"}));
    assert_eq!(bs, 200);
    let lessons = bb["lessons"].as_array().cloned().unwrap_or_default();
    let ck: Vec<&Value> = lessons.iter().filter(|l| l["claim_key"] == json!("deploy-policy")).collect();
    assert_eq!(ck.len(), 1, "only the winning position surfaces: {ck:?}");
    let winner_text = serde_json::to_string(&ck[0]).unwrap();
    assert!(winner_text.contains("owner-corrected") || winner_text.contains("owner"),
        "the owner position wins: {winner_text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unfiltered_value_view_excludes_unauthorized_activity_projects() {
    // HIGH #2: an owner authorized only for project-a must never see
    // project-b recipient activity — recipient identity, installation actor,
    // timing — in the UNFILTERED rollup, exactly as the filtered view
    // already enforced.
    let dir = tmpdir("valuemis");
    let policy = dir.join("policy.json");
    std::fs::write(&policy, serde_json::to_string_pretty(&json!({
        "keys": {
            KEY_AGENT: { "installation": "agent-a", "projects": ["project-a"], "publish_targets": ["project-b"] },
            KEY_BONLY: { "installation": "laptop-b", "projects": ["project-b"] },
            KEY_OWNER: { "installation": "owner", "projects": ["project-a", "project-b"], "owner": true },
            "gk-owner-aonly-secret": { "installation": "owner-a", "projects": ["project-a"], "owner": true }
        }
    })).unwrap()).unwrap();
    let db = dir.join("t.db");
    let server = spawn_server(&db, &policy);
    let ev = seed_evidence(&server.rest, KEY_AGENT, "evt-vm-ev", "project-a", "backing evidence verbatim text");
    let (s, b) = post_key(&server.rest, "/v1/lessons", KEY_AGENT, json!({
        "event_id": "evt-vm-l", "project": "project-a", "audience": ["project-b"],
        "category": "task", "scope": "probe", "use_when": "Use when value-leak probes run",
        "check_locally": "probe", "what_was_tried": "probe", "outcome": "probe",
        "verification_status": "observed", "supports": [ev]
    }));
    assert_eq!(s, 200, "lesson: {b}");
    // project-b agent searches with explicit attestation → delivery recorded under project-b
    let (ss, _) = post_key(&server.rest, "/v1/search", KEY_BONLY, json!({
        "query": "value-leak probes", "active_project": "project-b"
    }));
    assert_eq!(ss, 200);
    // owner-a (project-a only) unfiltered rollup: no project-b activity
    let (_, va) = get_key(&server.rest, "/v1/value", "gk-owner-aonly-secret");
    let va_s = serde_json::to_string(&va).unwrap();
    assert!(!va_s.contains("laptop-b"), "recipient installation must not leak: {va_s}");
    // the dual owner sees it — control proving the event exists
    let (_, vb) = get_key(&server.rest, "/v1/value?project=project-b", KEY_OWNER);
    assert!(serde_json::to_string(&vb).unwrap().contains("laptop-b"), "control: authorized owner sees the activity");
    let _ = std::fs::remove_dir_all(&dir);
}
