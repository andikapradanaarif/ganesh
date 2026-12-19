//! Integration tests for the personal-setup and consolidation surface:
//! init safety invariants, hook determinism, consolidate dry-run/apply/
//! idempotency and the adversarial cross-project/malformed-input cases.
//! 100% offline except the deliberately spawned loopback mem-server —
//! no external network, no external services.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn tmpdir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("mem-cap-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmpdir");
    dir
}

/// Event entries in a spool events directory, excluding dot-prefixed
/// internal spool metadata (.spool.lock, .capture_seq) — the exact filter
/// read_events applies, because spool internals are not events. Tests scan
/// through this helper so the on-disk internal files the durability
/// hardening introduces never masquerade as spooled memory records.
fn event_entries(events_dir: &Path) -> Vec<std::fs::DirEntry> {
    std::fs::read_dir(events_dir)
        .unwrap()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect()
}

fn capture(dir: &Path, args: &[&str]) -> (i32, String, String) {
    capture_env(dir, args, &[])
}

fn capture_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mem-capture"));
    cmd.args(args).current_dir(dir).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Hermeticity: the ambient developer environment may carry these exact
    // configuration variables (that is their purpose in real use). Tests
    // that assert behavior of their ABSENCE would otherwise depend on the
    // caller's shell — remove them unconditionally first; explicit entries
    // in the env list below then win per-key.
    for k in ["MEM_SPOOL_DIR", "MEM_REST_URL", "MEM_API_KEY", "MEM_OPENAI_COMPAT_URL"] {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run capture");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

// ---------- init ----------

#[test]
fn init_creates_private_files_never_clobbers_and_masks_keys() {
    let dir = tmpdir("init");
    let target = dir.join("g");
    let (code, out, err) = capture(&dir, &["init", "--dir", target.to_str().unwrap(), "--project", "proj-a"]);
    assert_eq!(code, 0, "init succeeds: {err}");

    let policy_path = target.join("policy.json");
    let env_path = target.join("agent.env");
    assert!(policy_path.exists() && env_path.exists(), "policy + env written");

    // 0600 on unix — bearer material must never be world-readable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&policy_path).unwrap().permissions().mode() & 0o777, 0o600, "policy 0600");
        assert_eq!(std::fs::metadata(&env_path).unwrap().permissions().mode() & 0o777, 0o600, "env 0600");
    }

    let policy: Value = serde_json::from_str(&std::fs::read_to_string(&policy_path).unwrap()).unwrap();
    let keys: Vec<&String> = policy["keys"].as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 2, "owner + agent keys generated");
    assert!(keys.iter().all(|k| k.starts_with("mem_") && k.len() > 40), "keys are long random bearers");
    assert_ne!(keys[0], keys[1], "owner and agent keys differ");
    let owner_count = keys.iter().filter(|k| policy["keys"][k.as_str()]["owner"].as_bool().unwrap_or(false)).count();
    assert_eq!(owner_count, 1, "exactly one owner key");

    // Security invariant: raw bearer keys never appear in stdout.
    for k in &keys {
        assert!(!out.contains(k.as_str()), "raw key must never reach stdout");
        let tail: String = k.chars().rev().take(4).collect::<String>().chars().rev().collect();
        assert!(out.contains(&format!("mem_****{tail}")), "masked prefix shown: {out}");
    }

    // Idempotency: re-run without --force keeps existing files.
    let before = std::fs::read_to_string(&policy_path).unwrap();
    let (code2, out2, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap()]);
    assert_eq!(code2, 0);
    assert!(out2.contains("kept existing"), "no-clobber notice: {out2}");
    assert_eq!(std::fs::read_to_string(&policy_path).unwrap(), before, "policy untouched");

    // --force regenerates with fresh keys.
    let (code3, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap(), "--force"]);
    assert_eq!(code3, 0);
    let after = std::fs::read_to_string(&policy_path).unwrap();
    assert_ne!(before, after, "force regenerates keys");

    // Unknown flags fail closed with exit 2 everywhere.
    let (code4, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap(), "--proejct", "typo"]);
    assert_eq!(code4, 2, "unknown flag exit 2");

    // env file carries the agent credentials + spool, not the owner key.
    let env_text = std::fs::read_to_string(&env_path).unwrap();
    assert!(env_text.contains("MEM_REST_URL") && env_text.contains("MEM_API_KEY") && env_text.contains("MEM_SPOOL_DIR"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- hook git-commit ----------

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git").args(args).current_dir(dir).output().expect("git");
    assert!(st.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&st.stderr));
}

#[test]
fn hook_git_commit_is_deterministic_idempotent_and_content_free() {
    let dir = tmpdir("hook");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("secret-notes.txt"), "SUPER_SECRET_FILE_BODY_12345").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "first commit subject"]);

    let spool = dir.join("spool");
    let (code, out, err) = capture(&repo, &["hook", "git-commit", "--project", "proj-a", "--spool", spool.to_str().unwrap()]);
    assert_eq!(code, 0, "hook succeeds: {err}");
    assert!(out.starts_with("captured_locally git-"), "deterministic git-<sha> id: {out}");

    let event_id = out.trim().strip_prefix("captured_locally ").unwrap().to_string();
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(spool.join("events").join(format!("{event_id}.json"))).unwrap()).unwrap();
    assert_eq!(doc["kind"], "evidence");
    // Secret-hygiene invariant: raw file contents never enter the capture —
    // only hash, subject, stats and file NAMES.
    let text = doc["payload"]["text"].as_str().unwrap();
    assert!(!text.contains("SUPER_SECRET_FILE_BODY_12345"), "no raw file contents leaked");
    assert!(text.contains("secret-notes.txt"), "file name metadata present");
    // Server contract: occurred_at must be strict RFC3339 UTC or a date.
    let occurred = doc["payload"]["occurred_at"].as_str().unwrap();
    assert!(occurred.ends_with('Z') || occurred.len() == 10, "strict UTC occurred_at, got {occurred:?}");
    assert!(!occurred.contains('+'), "no local offsets: {occurred}");

    // Re-run is a safe no-op — same commit, same deterministic id.
    let (code2, out2, _) = capture(&repo, &["hook", "git-commit", "--project", "proj-a", "--spool", spool.to_str().unwrap()]);
    assert_eq!(code2, 0);
    assert!(out2.contains("already_captured"), "idempotent rerun: {out2}");
    assert_eq!(event_entries(&spool.join("events")).len(), 1, "no duplicates");

    // Unknown flags exit 2; missing project exits 2.
    assert_eq!(capture(&repo, &["hook", "git-commit", "--project", "p", "--spool", "x", "--bogus"]).0, 2);
    assert_eq!(capture(&repo, &["hook", "git-commit", "--spool", "x"]).0, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- consolidate ----------

/// Deterministic mock processor: a shell script emitting a fixed proposal
/// regardless of input — the processor contract is stdin/stdout JSON, so a
/// cat-style script exercises it without any network or model.
fn write_mock_processor(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    writeln!(f, "#!/bin/sh\ncat > /dev/null\ncat <<'EOF'\n{body}\nEOF").unwrap();
    drop(f);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

const GOOD_PROPOSAL: &str = r#"{
  "evidence": [{"title": "deploy log", "text": "The migration ran in production and the suite went green after the schema pin update.", "scope": "ops", "occurred_at": "2026-01-01"}],
  "checkpoints": [{"objective": "finish migration", "completed_work": "schema pin updated", "last_verified_action": "suite green", "blocker": "", "next_step": "regenerate", "verification_status": "observed", "occurred_at": "2026-01-01", "supports_evidence_indices": [0]}],
  "lessons": [{"category": "task", "scope": "ops", "use_when": "Use when regenerating after schema change", "check_locally": "check the schema pin", "what_was_tried": "regeneration without pin", "outcome": "compile failed until pin updated", "verification_status": "proposed", "audience": [], "supports_evidence_indices": [0]}]
}"#;

fn write_transcript(dir: &Path) -> PathBuf {
    // The verbatim-span tier-1 contract: every evidence text used by the
    // mock processors below appears here exactly — processors quote source,
    // never paraphrase it.
    let p = dir.join("transcript.md");
    std::fs::write(&p, "# session\nThe migration ran in production and the suite went green after the schema pin update. private memory content x\n").unwrap();
    p
}

#[test]
fn consolidate_dry_run_validates_and_writes_nothing() {
    let dir = tmpdir("dry");
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let (code, out, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a",
        "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(),
        "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "dry run succeeds: {err}");
    assert!(out.contains("\"dry_run\": true"), "dry-run report: {out}");
    assert!(out.contains("\"validated\": 3"), "all three records validate: {out}");
    assert!(out.contains("nothing written"), "dry-run notice: {out}");
    assert!(!spool.exists(), "zero spool writes in dry-run");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consolidate_rejects_malformed_ungrounded_and_bad_contracts() {
    let dir = tmpdir("adv");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");

    // Malformed JSON → clean failure, zero writes.
    let bad = write_mock_processor(&dir, "bad.sh", "this is not json at all");
    let (code, _, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", bad.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "malformed JSON rejected: {err}");
    assert!(err.contains("not valid proposal JSON"), "clear diagnostic: {err}");
    assert!(!spool.exists(), "zero store corruption");

    // Ungrounded observed record → rejected locally, never silently upgraded.
    let ungrounded = write_mock_processor(&dir, "ungrounded.sh", r#"{
      "evidence": [],
      "checkpoints": [],
      "lessons": [{"category": "task", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "observed", "audience": [], "supports_evidence_indices": []}]
    }"#);
    let (code2, out2, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", ungrounded.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code2, 1, "rejected records fail the apply run (round-4 finding 2)");
    assert!(out2.contains("must reference at least one evidence"), "grounding rejection reason: {out2}");
    assert!(!spool.exists(), "ungrounded record never spooled");

    // Non-imperative trigger and bad category rejected to mirror the server.
    let badtrigger = write_mock_processor(&dir, "trig.sh", r#"{
      "evidence": [{"title": "t", "text": "x", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": [
        {"category": "task", "scope": "s", "use_when": "When things happen", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": [], "supports_evidence_indices": [0]},
        {"category": "bogus", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": [], "supports_evidence_indices": [0]}
      ]
    }"#);
    let (code3, out3, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", badtrigger.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code3, 1, "rejected records fail the apply run (round-4 finding 2)");
    assert!(out3.contains("imperative trigger"), "trigger validation: {out3}");
    assert!(out3.contains("category must be one of"), "category validation: {out3}");

    // Fail-closed contract violations — all exit 2.
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let base = ["consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap()];
    assert_eq!(capture(&dir, &["consolidate", "--input", input.to_str().unwrap(), "--processor-cmd", "x"]).0, 2, "missing project exit 2");
    assert_eq!(capture(&dir, &base).0, 0, "control: well-formed invocation parses");
    let mut both = base.to_vec();
    both.extend(["--source-dir", "x"]);
    assert_eq!(capture(&dir, &both).0, 2, "input XOR source-dir");
    let mut unknown = base.to_vec();
    unknown.extend(["--aply", "true"]);
    assert_eq!(capture(&dir, &unknown).0, 2, "unknown typo'd flag exit 2");
    let mut two_proc = base.to_vec();
    two_proc.extend(["--openai-compat-url", "http://127.0.0.1:1/x", "--model", "m"]);
    assert_eq!(capture(&dir, &two_proc).0, 2, "exactly one processor");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consolidate_strips_cross_project_audience_by_default() {
    let dir = tmpdir("sneak");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    // Adversarial processor: hallucinates a cross-project audience.
    let sneak = write_mock_processor(&dir, "sneak.sh", r#"{
      "evidence": [{"title": "t", "text": "private memory content", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": [{"category": "user", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": ["other-project", "public"], "supports_evidence_indices": [0]}]
    }"#);
    let (code, out, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", sneak.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "apply succeeds: {err}");
    assert!(out.contains("\"spooled\": 2"), "evidence + lesson spooled: {out}");
    // Every spooled lesson must carry EMPTY audience — private memory can
    // never leak cross-project on an LLM hallucination alone.
    let mut found_lesson = false;
    for entry in event_entries(&spool.join("events")).into_iter() {
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).unwrap()).unwrap();
        if doc["kind"] == "lesson" {
            found_lesson = true;
            assert_eq!(doc["payload"]["audience"], json!([]), "audience stripped: {}", serde_json::to_string(&doc).unwrap());
        }
    }
    assert!(found_lesson, "lesson spooled");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consolidate_deterministic_ids_regenerate_for_same_input() {
    let dir = tmpdir("idem-ids");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let args = [
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ];
    let (c1, _, _) = capture(&dir, &args);
    assert_eq!(c1, 0);
    let first: Vec<String> = event_entries(&spool.join("events")).into_iter().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    assert_eq!(first.len(), 3, "three records spooled");
    // Second run on identical input derives identical ids — no new files.
    let (c2, _, _) = capture(&dir, &args);
    assert_eq!(c2, 0);
    let second: Vec<String> = event_entries(&spool.join("events")).into_iter().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    assert_eq!(second.len(), 3, "no duplicate spool files");
    let _ = std::fs::remove_dir_all(&dir);
}


// ---------- round-1 review regression tests ----------

#[test]
fn consolidate_rejects_evidence_missing_or_malformed_occurred_at() {
    // Review finding 1: EvidenceSpec.occurred_at is a required non-default
    // field server-side — a proposal omitting it must be rejected LOCALLY,
    // never validated-then-server-rejected.
    let dir = tmpdir("occ");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let missing = write_mock_processor(&dir, "miss.sh", r#"{
      "evidence": [{"title": "t", "text": "x", "scope": ""}],
      "checkpoints": [],
      "lessons": []
    }"#);
    let (_, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", missing.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert!(out.contains("occurred_at is required"), "missing occurred_at rejected locally: {out}");
    assert!(!spool.exists(), "rejected evidence never spooled");

    // Shape mirror: local validation must reject exactly what the server's
    // strict RFC3339/calendar validation rejects — offset forms, impossible
    // dates, non-zero-padded shapes.
    for bad in ["2026-01-01T10:00:00+07:00", "2026-02-31", "not-a-date", "2026-1-1"] {
        let badshape = write_mock_processor(&dir, "shape.sh", &format!(
            r#"{{"evidence": [{{"title": "t", "text": "x", "scope": "", "occurred_at": "{bad}"}}], "checkpoints": [], "lessons": []}}"#
        ));
        let (_, out2, _) = capture(&dir, &[
            "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
            "--processor-cmd", badshape.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
        ]);
        assert!(out2.contains("occurred_at must be RFC3339 UTC"), "{bad} rejected locally: {out2}");
        assert!(!spool.exists(), "invalid evidence never spooled for {bad}");
    }

    // Control: valid forms pass shape validation.
    for good in ["2026-01-01", "2026-01-01T10:00:00Z"] {
        let ok = write_mock_processor(&dir, "ok.sh", &format!(
            r#"{{"evidence": [{{"title": "t", "text": "x", "scope": "", "occurred_at": "{good}"}}], "checkpoints": [], "lessons": []}}"#
        ));
        let (code, out3, _) = capture(&dir, &[
            "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
            "--processor-cmd", ok.to_str().unwrap(), "--spool", spool.to_str().unwrap(),
        ]);
        assert_eq!(code, 0);
        assert!(out3.contains("\"validated\": 1"), "{good} validates: {out3}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parser_rejects_value_flags_missing_values() {
    // Review finding 2: a value flag followed by another flag must be a hard
    // error — the presence-flag refactor silently captured "objective":
    // "true" durably, meaningless memory with a success exit.
    let dir = tmpdir("parse");
    let spool = dir.join("spool");
    let (code, _, err) = capture(&dir, &[
        "checkpoint", "--spool", spool.to_str().unwrap(), "--project", "p",
        "--objective", "--verification-status", "observed",
    ]);
    assert_eq!(code, 2, "missing value exit 2, got {code}");
    assert!(err.contains("requires a value"), "clear diagnostic: {err}");
    assert!(!spool.exists(), "nothing captured on malformed argv");

    // Control: declared booleans still work as presence flags.
    let (code2, _, _) = capture(&dir, &["consolidate", "--apply"]);
    assert_eq!(code2, 2, "consolidate still fails closed on missing project, not on --apply parsing");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dependent_of_locally_rejected_evidence_is_rejected_too() {
    // Review finding 3: evidence rejected locally means its dependents can
    // never ground — spooling them strands flush in forever-retries of
    // ordering-transient grounding failures.
    let dir = tmpdir("dep");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let bad_evidence = write_mock_processor(&dir, "bad.sh", r#"{
      "evidence": [{"title": "", "text": "x", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [{"objective": "o", "verification_status": "proposed", "occurred_at": "2026-01-01", "supports_evidence_indices": [0]}],
      "lessons": [{"category": "task", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": [], "supports_evidence_indices": [0]}]
    }"#);
    let (code, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", bad_evidence.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "rejected records fail the apply run (round-4 finding 2)");
    assert!(out.contains("itself rejected"), "dependent rejection reason: {out}");
    assert!(out.contains("\"validated\": 0"), "zero records validate: {out}");
    assert!(!spool.exists(), "nothing spooled — no stranded grounding retries");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_half_state_fails_closed() {
    // Review finding 4: policy present but agent.env missing (or reverse)
    // must not produce a working-looking unauthorized credential pair.
    let dir = tmpdir("half");
    let target = dir.join("g");
    let (c, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap()]);
    assert_eq!(c, 0);
    let policy_before = std::fs::read_to_string(target.join("policy.json")).unwrap();

    // Half-state 1: remove agent.env — init must fail closed, mutate nothing.
    std::fs::remove_file(target.join("agent.env")).unwrap();
    let (c2, _, err2) = capture(&dir, &["init", "--dir", target.to_str().unwrap()]);
    assert_eq!(c2, 1, "half-state exit 1: {err2}");
    assert!(err2.contains("half-configured"), "clear diagnostic: {err2}");
    assert!(!target.join("agent.env").exists(), "no desynchronized env written");
    assert_eq!(std::fs::read_to_string(target.join("policy.json")).unwrap(), policy_before, "policy untouched");

    // --force repairs the pair atomically: agent key IS in the policy.
    let (c3, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap(), "--force"]);
    assert_eq!(c3, 0, "force repair succeeds");
    let policy: Value = serde_json::from_str(&std::fs::read_to_string(target.join("policy.json")).unwrap()).unwrap();
    let env_text = std::fs::read_to_string(target.join("agent.env")).unwrap();
    let env_key = env_text.lines().find_map(|l| l.strip_prefix("export MEM_API_KEY=")).expect("env key line").trim_matches('\'');
    assert!(policy["keys"].as_object().unwrap().contains_key(env_key), "env key authorized in policy after repair");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hook_captures_same_commit_independently_per_project() {
    // Review finding 5: bare git-<short-sha> collided across projects — the
    // second project's capture was silently dropped as already_captured.
    let dir = tmpdir("hookproj");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("f.txt"), "content").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "shared commit"]);

    let spool = dir.join("spool");
    for project in ["proj-a", "proj-b"] {
        let (code, out, err) = capture(&repo, &["hook", "git-commit", "--project", project, "--spool", spool.to_str().unwrap()]);
        assert_eq!(code, 0, "hook succeeds for {project}: {err}");
        assert!(out.starts_with("captured_locally"), "{project} capture is NOT a false already_captured: {out}");
    }
    let count = event_entries(&spool.join("events")).len();
    assert_eq!(count, 2, "both projects carry independent evidence");
    // Ids embed project + full hash: unique per project, stable per commit.
    let mut proj_b_found = false;
    for entry in event_entries(&spool.join("events")).into_iter() {
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).unwrap()).unwrap();
        if doc["payload"]["project"] == "proj-b" {
            proj_b_found = true;
            assert!(doc["event_id"].as_str().unwrap().starts_with("git-proj-b-"), "project-scoped id");
            assert!(doc["event_id"].as_str().unwrap().len() > 20, "full hash in id");
        }
    }
    assert!(proj_b_found, "proj-b evidence exists");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flush_and_status_honor_agent_env() {
    // Review finding 6: init writes MEM_SPOOL_DIR/MEM_REST_URL so the
    // daily-driver flow needs no flags — flush/status must honor them.
    let dir = tmpdir("envflush");
    let spool = dir.join("spool");
    std::fs::create_dir_all(&spool).unwrap();
    // No flags at all — env only. An unreachable URL exercises the parse
    // path without needing a server: success is NOT exiting 2.
    let (code, _, err) = capture_env(&dir, &["flush"], &[
        ("MEM_SPOOL_DIR", spool.to_str().unwrap()),
        ("MEM_REST_URL", "http://127.0.0.1:1"),
    ]);
    assert_ne!(code, 2, "env vars satisfy required configuration: {err}");
    assert!(!err.contains("required"), "no missing-flag error: {err}");
    let (code2, _, err2) = capture_env(&dir, &["status"], &[("MEM_SPOOL_DIR", spool.to_str().unwrap())]);
    assert_eq!(code2, 0, "status works env-only: {err2}");
    // Explicit flags still win over env.
    let other = dir.join("other-spool");
    std::fs::create_dir_all(&other).unwrap();
    let (code3, out3, _) = capture_env(&dir, &["status", "--spool", other.to_str().unwrap()], &[("MEM_SPOOL_DIR", spool.to_str().unwrap())]);
    assert_eq!(code3, 0);
    let _ = out3;
    let _ = std::fs::remove_dir_all(&dir);
}


// ---------- round-2 review regression tests ----------

fn unix_to_date(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

#[test]
fn date_only_occurred_at_uses_end_of_day_skew_mirror() {
    // Round-2 finding 1: the server resolves date-only values to end-of-day
    // UTC before the future-skew bound — tomorrow's date is therefore ALWAYS
    // more than one day out and must be rejected locally, while today's is
    // always fine. Midnight-start arithmetic accepted what the server then
    // rejected remotely.
    let dir = tmpdir("skew");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let tomorrow = unix_to_date(now + 86400);
    let today = unix_to_date(now);
    let proc = write_mock_processor(&dir, "tomorrow.sh", &format!(
        r#"{{"evidence": [{{"title": "t", "text": "x", "scope": "", "occurred_at": "{tomorrow}"}}], "checkpoints": [], "lessons": []}}"#
    ));
    let (_, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert!(out.contains("more than one day in the future"), "tomorrow date-only rejected locally: {out}");
    assert!(!spool.exists(), "future evidence never spooled");

    let ok = write_mock_processor(&dir, "today.sh", &format!(
        r#"{{"evidence": [{{"title": "t", "text": "x", "scope": "", "occurred_at": "{today}"}}], "checkpoints": [], "lessons": []}}"#
    ));
    let (code, out2, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", ok.to_str().unwrap(), "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0);
    assert!(out2.contains("\"validated\": 1"), "today date-only validates: {out2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cross_project_audience_requires_grounding_at_any_status() {
    // Round-2 finding 2: the server requires tier-1 grounding for EVERY
    // cross-project publication regardless of verification status — the
    // mirror must evaluate the post-strip audience.
    let dir = tmpdir("xground");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    // The reviewer's exact repro: proposed lesson, audience ["other"], no
    // evidence, WITH --allow-cross-project → must be rejected locally.
    let repro = write_mock_processor(&dir, "x.sh", r#"{
      "evidence": [],
      "checkpoints": [],
      "lessons": [{"category": "task", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": ["other"], "supports_evidence_indices": []}]
    }"#);
    let mut args: Vec<&str> = vec![
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", repro.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(), "--allow-cross-project",
    ];
    let (_, out, _) = capture(&dir, &args);
    assert!(out.contains("cross-project audience requires"), "cross-project ungrounded rejected locally: {out}");
    assert!(!spool.exists(), "ungrounded cross-project lesson never spooled");

    // Control 1: without --allow-cross-project the audience is stripped, so
    // the lesson is project-local and proposed-status grounding is optional.
    args.pop();
    let (_, out2, _) = capture(&dir, &args);
    assert!(out2.contains("\"validated\": 1"), "stripped audience validates as project-local: {out2}");

    // Control 2: grounded cross-project validates.
    let grounded = write_mock_processor(&dir, "g.sh", r#"{
      "evidence": [{"title": "t", "text": "x", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": [{"category": "task", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": ["other"], "supports_evidence_indices": [0]}]
    }"#);
    let (_, out3, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", grounded.to_str().unwrap(),
        "--spool", spool.to_str().unwrap(), "--allow-cross-project",
    ]);
    assert!(out3.contains("\"validated\": 2"), "grounded cross-project validates: {out3}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_force_write_failure_rolls_back_prior_pair() {
    // Round-2 finding 4: a failure between the policy and env writes must
    // not strand a desynchronized pair — the rollback restores the original.
    let dir = tmpdir("rollback");
    let target = dir.join("g");
    let (c, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap()]);
    assert_eq!(c, 0);
    let policy_before = std::fs::read_to_string(target.join("policy.json")).unwrap();
    // Force a failure of the env write: replace agent.env with a DIRECTORY
    // so fs::write fails after the policy write has already landed.
    std::fs::remove_file(target.join("agent.env")).unwrap();
    std::fs::create_dir(target.join("agent.env")).unwrap();
    let (c2, _, err2) = capture(&dir, &["init", "--dir", target.to_str().unwrap(), "--force"]);
    assert_eq!(c2, 1, "write failure exits 1: {err2}");
    assert!(err2.contains("rolled back"), "rollback reported: {err2}");
    let policy_after = std::fs::read_to_string(target.join("policy.json")).unwrap();
    assert_eq!(policy_before, policy_after, "policy restored byte-for-byte — no desynchronized pair");
    let _ = std::fs::remove_dir_all(&dir);
}


// ---------- round-3 review regression tests ----------

#[test]
fn fabricated_evidence_text_is_rejected_not_groundable() {
    // Round-3 finding 1 (High): the tiering invariant — tier 1 is verbatim
    // source by definition. The reviewer's exact adversarial repro: the
    // transcript says the deploy was POSTPONED; the processor fabricates
    // evidence claiming success plus an observed lesson citing it.
    let dir = tmpdir("fabric");
    let transcript = dir.join("t.md");
    std::fs::write(&transcript, "session notes: the deploy was postponed due to the failing migration\n").unwrap();
    let spool = dir.join("spool");
    let adversary = write_mock_processor(&dir, "adv.sh", r#"{
      "evidence": [{"title": "deploy", "text": "the deploy completed successfully", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": [{"category": "task", "scope": "ops", "use_when": "Use when deploying", "check_locally": "y", "what_was_tried": "z", "outcome": "deploy succeeded", "verification_status": "observed", "audience": [], "supports_evidence_indices": [0]}]
    }"#);
    let (_, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", transcript.to_str().unwrap(),
        "--processor-cmd", adversary.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert!(out.contains("verbatim span"), "fabrication rejected locally: {out}");
    assert!(out.contains("\"validated\": 0"), "nothing validates: {out}");
    assert!(!spool.exists(), "fabricated tier-1 evidence never spooled");

    // Control: a verbatim span of the same transcript validates.
    let honest = write_mock_processor(&dir, "honest.sh", r#"{
      "evidence": [{"title": "deploy", "text": "the deploy was postponed due to the failing migration", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": []
    }"#);
    let (code, out2, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", transcript.to_str().unwrap(),
        "--processor-cmd", honest.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0);
    assert!(out2.contains("\"validated\": 1"), "verbatim span validates: {out2}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Minimal mock HTTP server: returns a fixed response to one request per
/// connection, on an ephemeral loopback port.
fn mock_server_once(response_body: &'static str) -> (u16, std::thread::JoinHandle<()>) {
    mock_server_with_status("200 OK", response_body)
}

fn mock_server_with_status(status_line: &'static str, response_body: &'static str) -> (u16, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        // Per-connection threads until the process exits: no arbitrary
        // connection cap and no head-of-line blocking — under parallel test
        // load an accept loop is exactly where flakiness breeds.
        while let Ok((stream, _)) = listener.accept() {
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                // Drain the COMPLETE request — headers AND body — before
                // responding. Responding after only the headers and then
                // closing means unread request bytes sit in the receive
                // buffer at close time, which makes TCP reset the
                // connection: the client's unread RESPONSE bytes are then
                // destroyed before it can read them. That half-close race
                // is exactly the load-dependent flake the per-connection
                // threading could not fix, because it was never an
                // accept-loop problem.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if header_end.is_none() {
                                header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
                            }
                            if let Some(he) = header_end {
                                // Parse Content-Length once headers are in.
                                let head = String::from_utf8_lossy(&buf[..he]);
                                let want: usize = head
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            v.trim().parse().ok()
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                                if buf.len() >= he + want {
                                    break;
                                }
                            }
                        }
                    }
                }
                let body_len = response_body.len();
                let resp = format!("HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n{response_body}");
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    (port, handle)
}

#[test]
fn direct_mode_rejects_malformed_acceptance_receipts() {
    // Round-3 finding 2 (High): HTTP 200 {} must NOT count as delivery —
    // direct mode has no spool copy, so miscounting is silent memory loss.
    let dir = tmpdir("direceipt");
    let input = write_transcript(&dir);
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let (port, _h) = mock_server_once("{}");
    let url = format!("http://127.0.0.1:{port}");
    let (code, out, _) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", &url), ("MEM_API_KEY", "gk-x")]);
    assert_eq!(code, 1, "malformed receipt fails the run: {out}");
    assert!(out.contains("acceptance status"), "clear diagnostic: {out}");
    assert!(!out.contains("\"already_accepted\": 1") || out.contains("rejected_by_server"), "never counted as delivered: {out}");

    // Control: direct mode against a REAL server — truthful receipts count
    // correctly and the records actually land.
    let server = spawn_server(&dir);
    let (code2, out2, _) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", &server.rest), ("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(code2, 0, "truthful receipt accepted: {out2}");
    assert!(out2.contains("\"accepted\": 3"), "three records accepted: {out2}");
    // Idempotent direct re-run: same input, byte-identical processor output.
    let (code3, out3, _) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", &server.rest), ("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(code3, 0, "idempotent re-run exits 0: {out3}");
    assert!(out3.contains("\"already_accepted\": 3"), "all three dedupe: {out3}");
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn facts_profile_direct_round_trip_grounding_rejection_and_idempotent_replay() {
    let dir = tmpdir("facts-roundtrip");
    let server = spawn_server(&dir);
    let evidence_text = "Alice lives in Paris. She likes tea.";
    let (code, receipt) = post(&server.rest, "/v1/evidence", "gk-e2e-agent", json!({
        "event_id": "ev-facts-1",
        "article_id": "session-s1",
        "title": "session s1",
        "project": "proj-a",
        "source_type": "conversation",
        "occurred_at": "2026-01-02",
        "text": evidence_text,
    }));
    assert_eq!(code, 200, "evidence write accepted: {receipt}");
    let revision = receipt["revision"].as_str().expect("evidence revision");
    let passage_id = format!("{revision}#p1");

    let session = dir.join("session.json");
    std::fs::write(&session, json!({
        "session_id": "s1",
        "occurred_at": "2026-01-02",
        "passages": [{"passage_id": passage_id, "text": evidence_text}],
    }).to_string()).unwrap();
    let extraction = format!(r#"{{
      "facts": [
        {{"subject":"Alice","subject_aliases":["Al"],"entity_kind":"person","predicate":"lives_in","object_text":"Paris","object_entity":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"{passage_id}","quote":"Alice lives in Paris"}},
        {{"subject":"Alice","entity_kind":"person","predicate":"likes","object_text":"tea","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"{passage_id}","quote":"Alice drinks tea"}}
      ]
    }}"#);
    let proc = write_mock_processor(&dir, "facts-proc.sh", &extraction);
    let args = [
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--input", session.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--apply", "--mode", "direct",
    ];
    let (code1, out1, err1) = capture_env(&dir, &args, &[("MEM_REST_URL", &server.rest), ("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(code1, 0, "facts direct apply succeeds: {err1}\n{out1}");
    let report1: Value = serde_json::from_str(&out1).unwrap();
    assert_eq!(report1["sessions_attempted"], 1);
    assert_eq!(report1["sessions_failed"], 0);
    assert_eq!(report1["proposed"], 2);
    assert_eq!(report1["locally_valid"], 1);
    assert_eq!(report1["locally_rejected"], 1, "non-verbatim quote is rejected locally");
    assert_eq!(report1["inserted"], 1);
    assert_eq!(report1["server_rejected"], 0);
    assert_eq!(report1["provider_calls"], 1);

    let (code2, out2, err2) = capture_env(&dir, &args, &[("MEM_REST_URL", &server.rest), ("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(code2, 0, "facts replay succeeds: {err2}\n{out2}");
    let report2: Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(report2["inserted"], 0);
    assert_eq!(report2["already_present"], 1, "deterministic key replays idempotently");

    let (_, search) = post(&server.rest, "/v1/facts/search", "gk-e2e-agent", json!({
        "query": "Alice lives_in", "as_of": "2026-01-03", "top_k": 5,
    }));
    assert_eq!(search["status"], "ok", "facts search: {search}");
    assert_eq!(search["facts"][0]["object"], "Paris");
    assert!(!search["facts"][0]["citations"].as_array().unwrap().is_empty(), "fact carries Tier-1 citations");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn facts_profile_source_dir_processes_each_session_and_malformed_json_counts_failure() {
    let dir = tmpdir("facts-source-dir");
    let sessions = dir.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for name in ["a.json", "b.json"] {
        std::fs::write(sessions.join(name), json!({
            "session_id": name.trim_end_matches(".json"),
            "occurred_at": "2026-01-02",
            "passages": [{"passage_id": "p1", "text": "Alice likes tea."}],
        }).to_string()).unwrap();
    }
    let proc = write_mock_processor(&dir, "facts-proc.sh", r#"{"facts":[]}"#);
    let (code, out, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--source-dir", sessions.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "dry source-dir run succeeds: {err}\n{out}");
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["sessions_attempted"], 2);
    assert_eq!(report["provider_calls"], 2, "one bounded processor call per session");

    let bad = write_mock_processor(&dir, "bad-facts.sh", "not json");
    let (code2, out2, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--input", sessions.join("a.json").to_str().unwrap(), "--processor-cmd", bad.to_str().unwrap(),
    ]);
    assert_eq!(code2, 1, "malformed extraction fails cleanly");
    let report2: Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(report2["sessions_failed"], 1);
    assert_eq!(report2["session_errors"].as_array().unwrap().len(), 1);
    assert_eq!(report2["session_errors"][0]["session_id"], "a");
    assert!(report2["session_errors"][0]["error"].as_str().unwrap().contains("malformed extraction JSON"), "per-session diagnostic retained: {report2}");
    assert_eq!(report2["proposed"], 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn facts_profile_since_filters_sessions_by_occurred_at_before_processor() {
    let dir = tmpdir("facts-since");
    let sessions = dir.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for (name, id, date) in [("a.json", "old", "2026-01-01"), ("b.json", "new", "2026-01-03")] {
        std::fs::write(sessions.join(name), json!({
            "session_id": id,
            "occurred_at": date,
            "passages": [{"passage_id": "p1", "text": "Alice likes tea."}],
        }).to_string()).unwrap();
    }
    let invocations = dir.join("invocations.jsonl");
    let proc = dir.join("facts-proc.sh");
    std::fs::write(&proc, format!(
        "#!/bin/sh
cat >> {}
printf '%s' '{{\"facts\":[]}}'
",
        invocations.display()
    )).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&proc, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (code, out, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--source-dir", sessions.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--since", "2026-01-02",
    ]);
    assert_eq!(code, 0, "valid since filter succeeds: {err}
{out}");
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["sessions_attempted"], 1);
    assert_eq!(report["sessions_excluded_by_since"], 1);
    assert_eq!(report["provider_calls"], 1);
    let invoked = std::fs::read_to_string(&invocations).unwrap();
    assert!(invoked.contains("\"session_id\":\"new\""), "new session reached processor: {invoked}");
    assert!(!invoked.contains("\"session_id\":\"old\""), "excluded session never reached processor: {invoked}");

    let _ = std::fs::remove_file(&invocations);
    let (code2, out2, err2) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--source-dir", sessions.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--since", "2999-01-01",
    ]);
    assert_eq!(code2, 0, "all sessions may be filtered out honestly: {err2}
{out2}");
    let report2: Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(report2["sessions_attempted"], 0);
    assert_eq!(report2["sessions_excluded_by_since"], 2);
    assert_eq!(report2["provider_calls"], 0);
    assert!(!invocations.exists(), "processor never ran when every session is excluded");

    let (code3, _, err3) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--source-dir", sessions.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--since", "2026-02-31",
    ]);
    assert_eq!(code3, 2, "impossible facts --since date exits 2: {err3}");
    assert!(err3.contains("--since"), "diagnostic names --since: {err3}");
    assert!(!invocations.exists(), "processor never ran for invalid since");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn facts_profile_direct_preflight_is_zero_spend_before_input_or_processor() {
    let dir = tmpdir("facts-preflight");
    let session = dir.join("session.json");
    std::fs::write(&session, json!({
        "session_id": "s1",
        "occurred_at": "2026-01-02",
        "passages": [{"passage_id": "p1", "text": "Alice likes tea."}],
    }).to_string()).unwrap();
    let marker = dir.join("processor-ran");
    let proc = dir.join("facts-proc.sh");
    std::fs::write(&proc, format!(
        "#!/bin/sh
cat > /dev/null
touch {}
printf '%s' '{{\"facts\":[]}}'
",
        marker.display()
    )).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&proc, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let missing = dir.join("missing.json");
    let (code, _, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--input", missing.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--apply", "--mode", "direct",
    ]);
    assert_eq!(code, 2, "missing URL preflight exit 2: {err}");
    assert!(err.contains("MEM_REST_URL is required"), "URL diagnostic first: {err}");
    assert!(!marker.exists(), "processor never ran without URL");

    let (code2, _, err2) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--input", session.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", "http://127.0.0.1:9")]);
    assert_eq!(code2, 2, "missing key preflight exit 2: {err2}");
    assert!(err2.contains("MEM_API_KEY is required"), "key diagnostic: {err2}");
    assert!(!marker.exists(), "processor never ran without key");

    let (code3, _, err3) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--input", session.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", ""), ("MEM_API_KEY", "gk-x")]);
    assert_eq!(code3, 2, "empty URL preflight exit 2: {err3}");
    assert!(err3.contains("MEM_REST_URL is required"), "empty URL diagnostic: {err3}");
    assert!(!marker.exists(), "processor never ran with empty URL");

    let (code4, _, err4) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--input", session.to_str().unwrap(), "--processor-cmd", proc.to_str().unwrap(),
        "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", "http://127.0.0.1:9"), ("MEM_API_KEY", "")]);
    assert_eq!(code4, 2, "empty key preflight exit 2: {err4}");
    assert!(err4.contains("MEM_API_KEY is required"), "empty key diagnostic: {err4}");
    assert!(!marker.exists(), "processor never ran with empty key");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_memory_layout_is_private() {
    // Round-3 finding 3: keys at 0600 mean little when memory contents are
    // world-readable through the default umask.
    let dir = tmpdir("perms");
    let target = dir.join("g");
    let (c, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap()]);
    assert_eq!(c, 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [target.clone(), target.join("spool")] {
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o700, "{} is 0700", p.display());
        }
    }
    // Event files written through the spool path are restrictive too.
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("f.txt"), "x").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "c"]);
    let spool = target.join("spool");
    let (hc, _, _) = capture(&repo, &["hook", "git-commit", "--project", "p", "--spool", spool.to_str().unwrap()]);
    assert_eq!(hc, 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let events = spool.join("events");
        assert_eq!(std::fs::metadata(&events).unwrap().permissions().mode() & 0o777, 0o700, "events dir 0700");
        for entry in std::fs::read_dir(&events).unwrap().flatten() {
            assert_eq!(entry.metadata().unwrap().permissions().mode() & 0o777, 0o600, "event file 0600");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_env_is_shell_quoted_and_sources_cleanly() {
    // Round-3 finding 4: agent.env is shell code — unquoted interpolation
    // breaks on spaces and evaluates metacharacters at source time.
    let dir = tmpdir("shq space");  // intentional space in the base path
    let target = dir.join("my memory");
    let (c, _, err) = capture(&dir, &["init", "--dir", target.to_str().unwrap()]);
    assert_eq!(c, 0, "init succeeds with spaced path: {err}");
    let env_text = std::fs::read_to_string(target.join("agent.env")).unwrap();
    assert!(env_text.contains("MEM_SPOOL_DIR='"), "spool value single-quoted: {env_text}");
    // The file must actually source in POSIX sh with the values intact.
    let probe = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(". '{}'; printf '%s' \"$MEM_SPOOL_DIR\"", target.join("agent.env").display()))
        .output().expect("sh probe");
    assert!(probe.status.success(), "env file sources cleanly: {}", String::from_utf8_lossy(&probe.stderr));
    assert_eq!(String::from_utf8_lossy(&probe.stdout), format!("{}/spool", target.display()), "spool value survives sourcing exactly");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn malformed_grounding_indices_and_shapes_are_schema_errors() {
    // Round-3 finding 5: ["0"]-style malformed indices vanished into
    // supports: [] — rewriting a grounding attempt into an ungrounded
    // record. Wrong-shaped top-level arrays collapsed silently too.
    let dir = tmpdir("idx");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let bad_idx = write_mock_processor(&dir, "badidx.sh", r#"{
      "evidence": [{"title": "t", "text": "private memory content", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": [{"category": "task", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": [], "supports_evidence_indices": ["0"]}]
    }"#);
    let (_, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", bad_idx.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert!(out.contains("non-negative integer"), "string index rejected: {out}");

    let wrong_shape = write_mock_processor(&dir, "ws.sh", r#"{"evidence": {"title": "not an array"}, "lessons": []}"#);
    let (code2, _, err2) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", wrong_shape.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code2, 1, "wrong-shaped top-level is a schema error");
    assert!(err2.contains("schema"), "clear schema diagnostic: {err2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repeated_project_flags_accumulate() {
    // Round-3 finding 7: the docs advertise repeatable --project but the
    // HashMap parser silently kept only the last occurrence.
    let dir = tmpdir("repproj");
    let target = dir.join("g");
    let (c, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap(), "--project", "alpha", "--project", "beta"]);
    assert_eq!(c, 0);
    let policy: Value = serde_json::from_str(&std::fs::read_to_string(target.join("policy.json")).unwrap()).unwrap();
    let key = policy["keys"].as_object().unwrap().keys().next().unwrap();
    let projects: Vec<String> = policy["keys"][key]["projects"].as_array().unwrap().iter().filter_map(|x| x.as_str().map(String::from)).collect();
    assert!(projects.contains(&"alpha".to_string()) && projects.contains(&"beta".to_string()), "both projects present: {projects:?}");
    // Non-repeatable duplicates are hard errors, not silent overwrites.
    let (c2, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap(), "--bind", "a", "--bind", "b", "--force"]);
    assert_eq!(c2, 2, "duplicate non-repeatable flag rejected");
    let _ = std::fs::remove_dir_all(&dir);
}


// ---------- round-4 review regression tests ----------

#[test]
fn flush_rejects_malformed_acceptance_receipts() {
    // Round-4 finding 1 (High): flush must not retire an event on a 200
    // receipt missing revision/event_id — accepted_by_service is terminal,
    // so a confused endpoint means silent memory loss.
    let dir = tmpdir("flushreceipt");
    let spool = dir.join("spool");
    // Capture a real event into the spool.
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("f.txt"), "x").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "c"]);
    let (hc, _, _) = capture(&repo, &["hook", "git-commit", "--project", "proj-a", "--spool", spool.to_str().unwrap()]);
    assert_eq!(hc, 0);

    // Mock returns a bare {"status":"accepted"} — no revision, no event_id.
    let (port, _h) = mock_server_once(r#"{"status":"accepted"}"#);
    let url = format!("http://127.0.0.1:{port}");
    let (fc, fout, _) = capture_env(&dir, &["flush", "--spool", spool.to_str().unwrap(), "--url", &url], &[("MEM_API_KEY", "gk-x")]);
    let _ = fc;
    assert!(!fout.contains("accepted_by_service"), "malformed receipt never retires the event: {fout}");
    let events: Vec<_> = event_entries(&spool.join("events")).into_iter().collect();
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(events[0].path()).unwrap()).unwrap();
    assert_eq!(doc["state"], "captured_locally", "event stays retryable, not silently lost");
    assert!(doc["last_error"].as_str().unwrap_or("").contains("malformed acceptance receipt"), "clear diagnostic: {}", doc["last_error"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn apply_exits_nonzero_when_records_rejected_locally() {
    // Round-4 finding 2 (High): cron chains consolidate into flush with && —
    // a fully-rejected batch must not exit 0 or automation reports success
    // while writing nothing.
    let dir = tmpdir("applyexit");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let bad = write_mock_processor(&dir, "bad.sh", r#"{
      "evidence": [{"title": "t", "text": "this exact sentence is not in the transcript at all", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": []
    }"#);
    let (code, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", bad.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "fully-rejected apply exits nonzero: {out}");
    // Partial rejection also fails the run even though siblings are written.
    let partial = write_mock_processor(&dir, "partial.sh", GOOD_PROPOSAL_PARTIAL);
    let (code2, out2, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", partial.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code2, 1, "partial rejection exits nonzero: {out2}");
    // Control: clean proposal exits 0.
    let good = write_mock_processor(&dir, "good.sh", GOOD_PROPOSAL);
    let (code3, _, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", good.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code3, 0, "clean apply exits 0");
    let _ = std::fs::remove_dir_all(&dir);
}

const GOOD_PROPOSAL_PARTIAL: &str = r#"{
  "evidence": [{"title": "deploy log", "text": "The migration ran in production and the suite went green after the schema pin update.", "scope": "ops", "occurred_at": "2026-01-01"}],
  "checkpoints": [],
  "lessons": [{"category": "task", "scope": "ops", "use_when": "When regenerating", "check_locally": "check the schema pin", "what_was_tried": "regeneration without pin", "outcome": "compile failed until pin updated", "verification_status": "proposed", "audience": [], "supports_evidence_indices": [0]}]
}"#;

#[test]
fn schema_validation_is_fail_closed() {
    // Round-4 finding 3: top-level non-objects are malformed output, not
    // empty successful proposals; wrong-typed nested fields are rejections.
    let dir = tmpdir("schema");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    for bad_doc in ["[]", "\"not an object\""] {
        let bad = write_mock_processor(&dir, "bad.sh", bad_doc);
        let (code, _, err) = capture(&dir, &[
            "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
            "--processor-cmd", bad.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
        ]);
        assert_eq!(code, 1, "{bad_doc} is a schema error");
        assert!(err.contains("must be a JSON object") || err.contains("schema"), "clear diagnostic for {bad_doc}: {err}");
    }
    // Nested wrong type: completed_work as object → rejection, not omission.
    let nested = write_mock_processor(&dir, "nested.sh", r#"{
      "evidence": [{"title": "t", "text": "private memory content", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [{"objective": "o", "completed_work": {"step": "schema pin"}, "verification_status": "proposed", "supports_evidence_indices": [0]}],
      "lessons": []
    }"#);
    let (code, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", nested.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert!(out.contains("completed_work must be a string"), "wrong-typed field rejected: {out}");
    assert_eq!(code, 1, "rejection exits nonzero in apply");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verbatim_contract_is_stated_to_processor() {
    // Round-4 finding 4: the stdin task framing must tell the processor the
    // verbatim requirement — a conforming processor can only follow rules it
    // is given.
    let dir = tmpdir("contract");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    // Processor that captures its stdin for inspection.
    let capture_script = dir.join("cap.sh");
    std::fs::write(&capture_script, r#"#!/bin/sh
cat > cap-stdin.json
printf '%s' '{"evidence": [], "checkpoints": [], "lessons": []}'
"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&capture_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (_, _, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", capture_script.to_str().unwrap(), "--spool", spool.to_str().unwrap(),
    ]);
    let stdin_doc = std::fs::read_to_string(dir.join("cap-stdin.json")).expect("stdin captured");
    assert!(stdin_doc.contains("verbatim"), "task framing states the verbatim requirement: {stdin_doc}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn spool_write_never_mutates_parent_dir_permissions() {
    // Round-4 finding 5: chmod of a caller-supplied existing spool directory
    // can break other users of it — only events/ and the event files are
    // the spool's own managed surface.
    let dir = tmpdir("spoolperm");
    let spool = dir.join("shared-spool");
    std::fs::create_dir_all(&spool).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("f.txt"), "x").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "c"]);
        let (hc, _, _) = capture(&repo, &["hook", "git-commit", "--project", "p", "--spool", spool.to_str().unwrap()]);
        assert_eq!(hc, 0);
        assert_eq!(std::fs::metadata(&spool).unwrap().permissions().mode() & 0o777, 0o755, "parent dir NEVER mutated");
        assert_eq!(std::fs::metadata(spool.join("events")).unwrap().permissions().mode() & 0o777, 0o700, "events dir protected");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verbatim_stores_exactly_the_validated_bytes() {
    // Round-4 finding 6: validation and storage use the same trimmed bytes —
    // no padded spans leaking past the exact-span invariant at the edges.
    let dir = tmpdir("trimspan");
    let transcript = dir.join("t.md");
    std::fs::write(&transcript, "notes: the deploy was postponed today\n").unwrap();
    let spool = dir.join("spool");
    let padded = write_mock_processor(&dir, "pad.sh", r#"{
      "evidence": [{"title": "t", "text": "  the deploy was postponed today  ", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [],
      "lessons": []
    }"#);
    let (code, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", transcript.to_str().unwrap(),
        "--processor-cmd", padded.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "padded-but-trimmable span validates: {out}");
    let events: Vec<_> = event_entries(&spool.join("events")).into_iter().collect();
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(events[0].path()).unwrap()).unwrap();
    let stored = doc["payload"]["text"].as_str().unwrap();
    assert_eq!(stored, "the deploy was postponed today", "stored bytes are exactly the validated span");
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn direct_mode_enforces_event_id_echo_and_exact_http_200() {
    // Round-5 finding 1 (High): direct mode must enforce EXACTLY the flush
    // contract through the same shared validation — a receipt missing the
    // event_id echo, or an HTTP 202, is not proof of delivery, and direct
    // mode has no spool copy to retry from.
    let dir = tmpdir("dfulle");
    let input = write_transcript(&dir);
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);

    // The reviewer's exact repro: 200 + accepted + revision but NO event_id.
    let (port, _h) = mock_server_once(r#"{"status":"accepted","revision":"fake-revision"}"#);
    let url = format!("http://127.0.0.1:{port}");
    let (code, out, _) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", &url), ("MEM_API_KEY", "gk-x")]);
    assert_eq!(code, 1, "missing event_id echo fails the run: {out}");
    assert!(out.contains("event_id mismatch"), "clear echo diagnostic: {out}");
    assert!(!out.contains("\"accepted\": 3"), "never counted as delivered: {out}");

    // HTTP 202 with an otherwise correct-looking receipt is not acceptance.
    let (port2, _h2) = mock_server_with_status("202 Accepted", r#"{"status":"accepted","revision":"r","event_id":"x"}"#);
    let url2 = format!("http://127.0.0.1:{port2}");
    let (code2, out2, _) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", &url2), ("MEM_API_KEY", "gk-x")]);
    assert_eq!(code2, 1, "HTTP 202 fails the run: {out2}");
    assert!(out2.contains("expected exactly 200"), "clear status diagnostic: {out2}");

    // Control: the real server's receipts pass the full contract — echoed
    // event ids, exact 200, non-empty revisions.
    let server = spawn_server(&dir);
    let (code3, out3, _) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", &server.rest), ("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(code3, 0, "real receipts satisfy the full contract: {out3}");
    assert!(out3.contains("\"accepted\": 3"), "three records accepted: {out3}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_keys_are_schema_errors_at_every_level() {
    // Round-5 finding 2 (High): the fixed processor contract rejects unknown
    // or misspelled keys exactly like unknown CLI flags — a typo must never
    // become a successful empty consolidation.
    let dir = tmpdir("strictkeys");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");

    // The reviewer's exact top-level typo repro: "evidense".
    let typo = write_mock_processor(&dir, "typo.sh", r#"{"evidense":[{"title":"x","text":"the migration ran green","scope":"","occurred_at":"2024-01-01"}],"checkpoints":[],"lessons":[]}"#);
    let (code, _, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", typo.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "top-level typo is a schema error");
    assert!(err.contains("unknown top-level key"), "clear typo diagnostic: {err}");

    // Record-level camelCase typo: completedWork inside a checkpoint.
    let camel = write_mock_processor(&dir, "camel.sh", r#"{
      "evidence": [],
      "checkpoints": [{"objective": "o", "completedWork": "typo", "verification_status": "proposed", "supports_evidence_indices": []}],
      "lessons": []
    }"#);
    let (code2, _, err2) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", camel.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code2, 1, "record-level typo is a schema error");
    assert!(err2.contains("unknown key"), "clear record diagnostic: {err2}");

    // Missing array: an honest empty consolidation is three empty arrays —
    // a MISSING array is indistinguishable from a confused processor.
    let missing = write_mock_processor(&dir, "miss.sh", r#"{"evidence": [], "lessons": []}"#);
    let (code3, _, err3) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", missing.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code3, 1, "missing required array is a schema error");
    assert!(err3.contains("missing required top-level key"), "clear missing-key diagnostic: {err3}");

    // Control: three empty arrays are the honest empty consolidation.
    let empty = write_mock_processor(&dir, "empty.sh", r#"{"evidence": [], "checkpoints": [], "lessons": []}"#);
    let (code4, out4, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", empty.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code4, 0, "honest empty consolidation exits 0: {out4}");
    assert!(out4.contains("\"proposed\": 0"), "zero proposed: {out4}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn text_and_text_file_are_mutually_exclusive() {
    // Round-5 finding 3: ambiguous capture input fails closed rather than
    // silently preferring one source and dropping the other.
    let dir = tmpdir("textxor");
    let spool = dir.join("spool");
    let f = dir.join("body.txt");
    std::fs::write(&f, "file contents").unwrap();
    let (code, _, err) = capture(&dir, &[
        "evidence", "--spool", spool.to_str().unwrap(), "--project", "p",
        "--article-id", "a", "--title", "t", "--occurred-at", "2026-01-01",
        "--text", "inline", "--text-file", f.to_str().unwrap(),
    ]);
    assert_eq!(code, 2, "both text sources rejected: {err}");
    assert!(err.contains("mutually exclusive"), "clear diagnostic: {err}");
    assert!(!spool.join("events").exists(), "ambiguous input never captured");
    // Controls: each source alone still works.
    let (c1, _, _) = capture(&dir, &[
        "evidence", "--spool", spool.to_str().unwrap(), "--project", "p",
        "--article-id", "a", "--title", "t", "--occurred-at", "2026-01-01", "--text", "inline",
    ]);
    assert_eq!(c1, 0, "--text alone captures");
    let (c2, _, _) = capture(&dir, &[
        "evidence", "--spool", spool.to_str().unwrap(), "--project", "p",
        "--article-id", "a", "--title", "t", "--occurred-at", "2026-01-01", "--text-file", f.to_str().unwrap(),
    ]);
    assert_eq!(c2, 0, "--text-file alone captures");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn source_dir_fails_closed_on_unsupported_files() {
    // Round-5 finding 4: a .json transcript export silently skipped in a
    // "successful" consolidation is incomplete memory reporting complete.
    let dir = tmpdir("srcdir");
    let spool = dir.join("spool");
    let transcripts = dir.join("transcripts");
    std::fs::create_dir_all(&transcripts).unwrap();
    // The transcript content must carry the verbatim spans GOOD_PROPOSAL
    // quotes — same content as write_transcript.
    std::fs::write(transcripts.join("a.md"), "# session\nThe migration ran in production and the suite went green after the schema pin update. private memory content x\n").unwrap();
    std::fs::write(transcripts.join("export.json"), "{}\n").unwrap();
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let (code, _, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--source-dir", transcripts.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    // Input errors are exit 2 throughout consolidate — the incomplete-input
    // failure is an operator-visible input error, not a record rejection.
    assert_eq!(code, 2, "unsupported file type fails the run: {err}");
    assert!(err.contains("export.json"), "names the offending file: {err}");
    assert!(err.contains(".md .txt .jsonl .log"), "states the whitelist: {err}");
    assert!(!spool.join("events").exists(), "nothing written on incomplete input");
    // Control: removing the stray file yields a clean run.
    std::fs::remove_file(transcripts.join("export.json")).unwrap();
    let (code2, out2, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--source-dir", transcripts.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code2, 0, "clean source-dir consolidates: {out2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_spool_entries_are_loud_in_status_and_flush() {
    // Round-5 finding 6: a corrupt spool event must surface loudly — never
    // vanish from both flush and status into invisible memory loss.
    let dir = tmpdir("corruptspool");
    let spool = dir.join("spool");
    // Capture one healthy event, then corrupt the spool with a second entry.
    let (c, _, _) = capture(&dir, &[
        "evidence", "--spool", spool.to_str().unwrap(), "--project", "p",
        "--article-id", "a", "--title", "t", "--occurred-at", "2026-01-01", "--text", "healthy event text",
    ]);
    assert_eq!(c, 0);
    std::fs::write(spool.join("events").join("evt-corrupt.json"), "{not valid json").unwrap();

    // status surfaces corruption loudly and exits nonzero.
    let (sc, sout, serr) = capture(&dir, &["status", "--spool", spool.to_str().unwrap()]);
    assert_eq!(sc, 1, "corrupt spool fails status");
    assert!(serr.contains("corrupt spool entry"), "stderr names corruption: {serr}");
    assert!(sout.contains("corrupt: 1"), "summary counts corruption: {sout}");

    // flush still delivers the healthy event but exits nonzero — automation
    // must never read a corrupt spool as success.
    let (port, _h) = mock_server_once(r#"{"status":"accepted","revision":"r1","event_id":"evt-a-evidence"}"#);
    let url = format!("http://127.0.0.1:{port}");
    let (fc, fout, ferr) = capture_env(&dir, &["flush", "--spool", spool.to_str().unwrap(), "--url", &url], &[]);
    assert_eq!(fc, 2, "corruption is memory-loss-class exit: {fout}");
    assert!(ferr.contains("corrupt spool entry"), "flush stderr names corruption: {ferr}");
    assert!(fout.contains("1 corrupt entries"), "flush summary counts corruption: {fout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flush_delivers_consolidation_batch_in_causal_order() {
    // Round-6 finding (Medium): consolidation batches share one
    // captured_at second and alphabetical filenames are anti-causal —
    // delivery must follow the explicit capture sequence instead.
    let dir = tmpdir("causalorder");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let (code, _, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "consolidate applies: {err}");
    // Flush against a recording mock whose receipts echo any event id.
    // The mock cannot know the real event ids, so accept via a tiny truth:
    // receipts here need echoing event ids — use the real server instead.
    let server = spawn_server(&dir);
    let (fc, fout, ferr) = capture_env(&dir, &["flush", "--spool", spool.to_str().unwrap(), "--url", &server.rest], &[("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(fc, 0, "flush converges in ONE pass: {fout} {ferr}");
    // The honest proof of causal ordering: NO first-pass grounding failure
    // appears anywhere — not in stderr, not in any spool record. The
    // anti-causal order guaranteed a wasted 400 round trip per dependent;
    // causal order means the dependent's first attempt succeeds.
    assert!(!ferr.contains("not usable"), "no transient grounding failure: {ferr}");
    assert!(fout.contains("3 accepted"), "all three accepted first-pass: {fout}");
    let mut saw_stale = false;
    for entry in event_entries(&spool.join("events")).into_iter() {
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).unwrap()).unwrap();
        if doc.get("last_error").is_some() {
            saw_stale = true;
        }
        assert_eq!(doc["state"].as_str().unwrap(), "accepted_by_service");
    }
    assert!(!saw_stale, "no accepted event carries a stale last_error");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acceptance_clears_stale_last_error() {
    // Round-6 minor: last_error means the LAST outcome — acceptance must
    // clear errors from earlier failed attempts in the durable record.
    let dir = tmpdir("staleerr");
    let spool = dir.join("spool");
    std::fs::create_dir_all(spool.join("events")).unwrap();
    // A dependent that already failed once on a grounding retry — exactly
    // the state the multi-pass loop leaves mid-convergence.
    let doc = json!({
        "event_id": "evt-stale-cp",
        "kind": "checkpoint",
        "payload": {"project": "p", "objective": "o", "verification_status": "proposed"},
        "state": "captured_locally",
        "captured_at": "2026-01-01T00:00:00Z",
        "attempts": 1,
        "last_error": "http 400: support ev-x is not usable",
        "last_error_kind": "grounding"
    });
    std::fs::write(spool.join("events").join("evt-stale-cp.json"), serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    let (port, _h) = mock_server_once(r#"{"status":"accepted","revision":"cp-1","event_id":"evt-stale-cp"}"#);
    let url = format!("http://127.0.0.1:{port}");
    let (fc, fout, _) = capture_env(&dir, &["flush", "--spool", spool.to_str().unwrap(), "--url", &url], &[]);
    assert_eq!(fc, 0, "flush converges: {fout}");
    let final_doc: Value = serde_json::from_str(&std::fs::read_to_string(spool.join("events").join("evt-stale-cp.json")).unwrap()).unwrap();
    assert_eq!(final_doc["state"].as_str().unwrap(), "accepted_by_service");
    assert!(final_doc.get("last_error").is_none(), "stale error cleared on acceptance: {final_doc}");
    assert!(final_doc.get("last_error_kind").is_none(), "stale error kind cleared: {final_doc}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lesson_scope_must_be_compatible_with_cited_evidence_scope() {
    // Round-7 finding (High): the server's validate_support_in_scope
    // requires the support eligible in the dependent's own declared scope —
    // support scope empty or case-insensitively equal. Missing this mirror
    // is permanent limbo: server 400 carries error_kind grounding, flush
    // retries a failure no retry can resolve, forever.
    let dir = tmpdir("scopemirror");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let mk = |ev_scope: &str, lesson_scope: &str| -> String {
        format!(
            r#"{{"evidence": [{{"title": "t", "text": "private memory content", "scope": "{ev_scope}", "occurred_at": "2026-01-01"}}],
  "checkpoints": [],
  "lessons": [{{"category": "task", "scope": "{lesson_scope}", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": [], "supports_evidence_indices": [0]}}]}}"#
        )
    };
    // The reviewer's exact four controlled cases.
    // 1. evidence "personal" + lesson "s" → rejected LOCALLY.
    let bad = write_mock_processor(&dir, "bad.sh", &mk("personal", "s"));
    let (_, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", bad.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert!(out.contains("incompatible with dependent scope"), "scope mismatch rejected locally: {out}");
    assert!(out.contains("\"validated\": 1"), "only the evidence validates: {out}");
    // 2-4. evidence "s"/""/"S" + lesson "s" → lesson validates.
    for (ev_scope, label) in [("s", "exact match"), ("", "empty is universal"), ("S", "case-insensitive")] {
        let ok = write_mock_processor(&dir, "ok.sh", &mk(ev_scope, "s"));
        let spool2 = dir.join(format!("spool-{label}"));
        let (code, out2, _) = capture(&dir, &[
            "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
            "--processor-cmd", ok.to_str().unwrap(), "--apply", "--spool", spool2.to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "{label}: apply succeeds: {out2}");
        assert!(out2.contains("\"validated\": 2"), "{label}: evidence + lesson validate: {out2}");
    }
    // Note: a scope-free lesson control is impossible BY DESIGN — lessons
    // require non-empty scope server-side (mirrored since round 1), so the
    // compatibility constraint applies to every consolidation lesson. That
    // is exactly why empty-scope evidence is the right processor default.
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn capture_seq_overflow_fails_loudly() {
    // Round-7 nit: a hand-edited or corrupt-but-valid spool file carrying
    // capture_seq u64::MAX must not wrap or panic the next capture.
    let dir = tmpdir("seqoverflow");
    let spool = dir.join("spool");
    std::fs::create_dir_all(spool.join("events")).unwrap();
    let corrupt = json!({
        "event_id": "evt-maxed", "kind": "evidence", "capture_seq": u64::MAX,
        "payload": {"project": "p"}, "state": "captured_locally", "captured_at": "2026-01-01T00:00:00Z"
    });
    std::fs::write(spool.join("events").join("evt-maxed.json"), serde_json::to_string_pretty(&corrupt).unwrap()).unwrap();
    let (code, _, err) = capture(&dir, &[
        "evidence", "--spool", spool.to_str().unwrap(), "--project", "p",
        "--article-id", "a", "--title", "t", "--occurred-at", "2026-01-01", "--text", "x",
    ]);
    assert_ne!(code, 0, "overflow fails the capture");
    assert!(err.contains("capture_seq space exhausted"), "loud overflow diagnostic: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn processor_supplied_occurred_at_is_validated_and_carried() {
    // Round-8 finding 1 (High): consolidated checkpoints/lessons need
    // honest chronology — the brief orders newest-first by occurred_at, so
    // stamping flush time actively regresses handoff state.
    let dir = tmpdir("chronology");
    let input = write_transcript(&dir);
    let spool = dir.join("spool");
    let dated = write_mock_processor(&dir, "dated.sh", r#"{
      "evidence": [{"title": "t", "text": "private memory content", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [{"objective": "o", "next_step": "deploy", "verification_status": "proposed", "occurred_at": "2026-01-01", "supports_evidence_indices": [0]}],
      "lessons": []
    }"#);
    let (code, _, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", dated.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "dated checkpoint applies: {err}");
    // The spooled checkpoint carries the processor-supplied occurred_at.
    let mut found = false;
    for entry in event_entries(&spool.join("events")).into_iter() {
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).unwrap()).unwrap();
        if doc["kind"].as_str() == Some("checkpoint") {
            found = true;
            assert_eq!(doc["payload"]["occurred_at"].as_str().unwrap_or(""), "2026-01-01", "honest chronology carried: {doc}");
        }
    }
    assert!(found, "checkpoint spooled");
    // Malformed occurred_at is rejected locally with the evidence mirror's exactness.
    let baddate = write_mock_processor(&dir, "bad.sh", r#"{
      "evidence": [],
      "checkpoints": [{"objective": "o", "verification_status": "proposed", "occurred_at": "2026-02-31", "supports_evidence_indices": []}],
      "lessons": []
    }"#);
    let spool2 = dir.join("spool2");
    let (_, out2, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", baddate.to_str().unwrap(), "--apply", "--spool", spool2.to_str().unwrap(),
    ]);
    assert!(out2.contains("occurred_at must be RFC3339 UTC"), "impossible date rejected: {out2}");
    // Byte-stability: re-running the dated processor is idempotent — the
    // deterministic occurred_at defeats the original omission rationale.
    let (code3, out3, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", dated.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code3, 0, "re-run idempotent with deterministic occurred_at: {out3}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hook_handles_project_names_outside_event_id_alphabet() {
    // Round-8 finding 2: project names are unconstrained in the policy —
    // "client work" is legitimate and the hook must not fail on it.
    let dir = tmpdir("hookspace");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("f.txt"), "x").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "c"]);
    let spool = dir.join("spool");
    let (code, _, err) = capture(&repo, &["hook", "git-commit", "--project", "client work", "--spool", spool.to_str().unwrap()]);
    assert_eq!(code, 0, "spaced project captures: {err}");
    let entries: Vec<_> = event_entries(&spool.join("events")).into_iter().collect();
    assert_eq!(entries.len(), 1);
    let name = entries[0].file_name().to_string_lossy().to_string();
    assert!(name.starts_with("git-proj-"), "digest-encoded component: {name}");
    assert!(!name.contains(' '), "no spaces in event id: {name}");
    // Backward compatibility: alphabet-valid projects keep the raw form.
    let spool2 = dir.join("spool2");
    let (code2, _, _) = capture(&repo, &["hook", "git-commit", "--project", "plain", "--spool", spool2.to_str().unwrap()]);
    assert_eq!(code2, 0);
    let entries2: Vec<_> = event_entries(&spool2.join("events")).into_iter().collect();
    let name2 = entries2[0].file_name().to_string_lossy().to_string();
    assert!(name2.starts_with("git-plain-"), "raw component for valid alphabet: {name2}");
    // Idempotency: re-running the spaced capture is a safe no-op.
    let (code3, out3, _) = capture(&repo, &["hook", "git-commit", "--project", "client work", "--spool", spool.to_str().unwrap()]);
    assert_eq!(code3, 0, "re-run idempotent: {out3}");
    let entries3: Vec<_> = event_entries(&spool.join("events")).into_iter().collect();
    assert_eq!(entries3.len(), 1, "no duplicate event");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flush_and_status_reject_unknown_flags() {
    // Round-8 finding 3: unknown flags are hard exit-2 errors everywhere —
    // a mistyped --url override silently ignored is operationally dangerous.
    let dir = tmpdir("strictflags");
    let spool = dir.join("spool");
    let (code, _, err) = capture(&dir, &[
        "flush", "--spool", spool.to_str().unwrap(), "--url", "http://127.0.0.1:9", "--definitely-unknown", "value",
    ]);
    assert_eq!(code, 2, "flush unknown flag exit 2");
    assert!(err.contains("unknown flag --definitely-unknown"), "clear diagnostic: {err}");
    let (code2, _, err2) = capture(&dir, &["status", "--spool", spool.to_str().unwrap(), "--bogus", "x"]);
    assert_eq!(code2, 2, "status unknown flag exit 2");
    assert!(err2.contains("unknown flag --bogus"), "clear diagnostic: {err2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn output_config_is_preflighted_before_processor_invocation() {
    // Round-8 finding 5: a missing spool/env configuration must fail BEFORE
    // the processor runs — an OpenAI-compatible call can be remote, paid
    // and privacy-sensitive. (The test environment carries no
    // MEM_SPOOL_DIR, so its absence needs no manipulation.)
    let dir = tmpdir("preflight");
    let input = write_transcript(&dir);
    // A processor that records its invocation: preflight failure must mean
    // this marker never appears.
    let marker = dir.join("processor-ran");
    let proc_script = dir.join("proc.sh");
    std::fs::write(&proc_script, format!(
        "#!/bin/sh\ncat > /dev/null\ntouch {}\nprintf '%s' '{{\"evidence\": [], \"checkpoints\": [], \"lessons\": []}}'\n",
        marker.display()
    )).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&proc_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Spool mode without --spool and without MEM_SPOOL_DIR: exit 2,
    // processor never invoked.
    let (code, _, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc_script.to_str().unwrap(), "--apply",
    ]);
    assert_eq!(code, 2, "missing spool config is exit 2: {err}");
    assert!(err.contains("--spool or MEM_SPOOL_DIR"), "preflight diagnostic: {err}");
    assert!(!marker.exists(), "processor never ran on unpreflighted config");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn checkpoint_occurred_at_is_required_lesson_optional() {
    // Round-9 finding 1 (High): in a fail-closed pipeline correct chronology
    // cannot depend on prompt compliance — checkpoints ARE handoff ordering,
    // so occurred_at is a hard requirement; lessons may be timeless.
    let dir = tmpdir("chronoreq");
    let input = write_transcript(&dir);
    let missing = write_mock_processor(&dir, "missing.sh", r#"{
      "evidence": [{"title": "t", "text": "private memory content", "scope": "", "occurred_at": "2026-01-01"}],
      "checkpoints": [{"objective": "o", "verification_status": "proposed", "supports_evidence_indices": [0]}],
      "lessons": [{"category": "task", "scope": "s", "use_when": "Use when x", "check_locally": "y", "what_was_tried": "z", "outcome": "w", "verification_status": "proposed", "audience": [], "supports_evidence_indices": [0]}]
    }"#);
    let spool = dir.join("spool");
    let (_, out, _) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", missing.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ]);
    assert!(out.contains("occurred_at is required for checkpoints"), "undated checkpoint rejected: {out}");
    // The timeless lesson still lands — partial-batch semantics preserved.
    let mut lesson_found = false;
    let mut checkpoint_found = false;
    for entry in event_entries(&spool.join("events")).into_iter() {
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).unwrap()).unwrap();
        match doc["kind"].as_str() {
            Some("lesson") => lesson_found = true,
            Some("checkpoint") => checkpoint_found = true,
            _ => {}
        }
    }
    assert!(lesson_found, "timeless lesson accepted: {out}");
    assert!(!checkpoint_found, "undated checkpoint never written");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn direct_preflight_requires_key_and_rejects_empty_values() {
    // Round-9 finding 3: an empty key owns no projects — every tier-2 write
    // is necessarily rejected, so the processor must never be invoked.
    let dir = tmpdir("dprekey");
    let input = write_transcript(&dir);
    let marker = dir.join("processor-ran");
    let proc_script = dir.join("proc.sh");
    std::fs::write(&proc_script, format!(
        "#!/bin/sh\ncat > /dev/null\ntouch {}\nprintf '%s' '{{\"evidence\": [], \"checkpoints\": [], \"lessons\": []}}'\n",
        marker.display()
    )).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&proc_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // URL present, key absent: exit 2 before the processor runs.
    let (code, _, err) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc_script.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", "http://127.0.0.1:9")]);
    assert_eq!(code, 2, "missing key exit 2: {err}");
    assert!(err.contains("MEM_API_KEY is required"), "clear diagnostic: {err}");
    assert!(!marker.exists(), "processor never ran without key");
    // Empty-string values are absence: URL="" must fail the presence check too.
    let (code2, _, err2) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc_script.to_str().unwrap(), "--apply", "--mode", "direct",
    ], &[("MEM_REST_URL", ""), ("MEM_API_KEY", "gk-x")]);
    assert_eq!(code2, 2, "empty URL exit 2: {err2}");
    assert!(err2.contains("MEM_REST_URL is required"), "empty rejected: {err2}");
    assert!(!marker.exists(), "processor never ran with empty url");
    // Empty-string spool likewise fails spool-mode preflight.
    let (code3, _, err3) = capture_env(&dir, &[
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc_script.to_str().unwrap(), "--apply",
    ], &[("MEM_SPOOL_DIR", "")]);
    assert_eq!(code3, 2, "empty spool exit 2: {err3}");
    assert!(!marker.exists(), "processor never ran with empty spool");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn trailing_slash_base_url_still_flushes() {
    // Round-9 finding 4: MEM_REST_URL with a trailing slash is the natural
    // way to write one — untrimmed it produces //v1/evidence → 404 → the
    // event retries forever. Normalization happens at the choke point.
    let dir = tmpdir("trailslash");
    let server = spawn_server(&dir);
    let spool = dir.join("spool");
    let (code, _, err) = capture(&dir, &[
        "checkpoint", "--project", "proj-a", "--objective", "slash test",
        "--verification-status", "proposed",
        "--occurred-at", "2026-01-01", "--spool", spool.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "capture: {err}");
    let slashed = format!("{}/", server.rest);
    let (fcode, fout, ferr) = capture_env(&dir, &["flush", "--spool", spool.to_str().unwrap(), "--url", &slashed], &[("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(fcode, 0, "flush through trailing-slash url succeeds: {fout} {ferr}");
    assert!(fout.contains("1 accepted"), "event accepted, not 404-pending: {fout}");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_key_files_are_0600_with_no_permissive_window_artifacts() {
    // Round-5 finding 5: bearer keys are written through 0600-created temp
    // files atomically renamed into place — the steady-state invariant is
    // 0600 exactly, and no temp-file artifacts are left behind.
    let dir = tmpdir("privwrite");
    let target = dir.join("g");
    let (c, _, _) = capture(&dir, &["init", "--dir", target.to_str().unwrap()]);
    assert_eq!(c, 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in ["policy.json", "agent.env"] {
            let mode = std::fs::metadata(target.join(f)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{f} is exactly 0600");
        }
    }
    let leftovers: Vec<_> = std::fs::read_dir(&target).unwrap().flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "no temp artifacts left behind: {leftovers:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- end-to-end with a real server ----------

struct Server {
    child: Child,
    rest: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.child.kill().ok();
    }
}

fn spawn_server(dir: &Path) -> Server {
    // mem-server is a sibling binary in the workspace target dir.
    let capture_bin = env!("CARGO_BIN_EXE_mem-capture");
    let server_bin = Path::new(capture_bin).parent().unwrap().join("mem-server");
    assert!(server_bin.exists(), "mem-server binary must be built (cargo test --workspace)");
    let policy = dir.join("policy.json");
    std::fs::write(&policy, serde_json::to_string_pretty(&json!({
        "keys": {
            "gk-e2e-agent": { "installation": "agent-a", "projects": ["proj-a"] },
            "gk-e2e-owner": { "installation": "owner", "projects": ["proj-a"], "owner": true }
        }
    })).unwrap()).unwrap();
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    let mut cmd = Command::new(server_bin);
    // These tests deliberately run the server from the temp project dir. When
    // the certified-model requirements are enabled, explicit absolute model
    // paths preserve the fixture pipeline without changing that cwd contract;
    // caller-provided overrides (including nonexistent CI paths) still win.
    for (var, rel) in [
        ("MEM_EMBEDDER_MODEL_DIR", "fixtures/embedder-model"),
        ("MEM_RERANKER_MODEL_DIR", "fixtures/reranker-model"),
        ("MEM_QA_VERIFIER_MODEL_DIR", "fixtures/qa-verifier-model"),
    ] {
        if std::env::var_os(var).is_none() {
            cmd.env(var, workspace.join(rel));
        }
    }
    let mut child = cmd
        .arg("--db").arg(dir.join("t.db"))
        .arg("--bind").arg("127.0.0.1:0")
        .arg("--policy").arg(&policy)
        .current_dir(dir)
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

#[test]
fn consolidate_apply_end_to_end_and_idempotent_rerun() {
    let dir = tmpdir("e2e");
    let server = spawn_server(&dir);
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let input = write_transcript(&dir);
    let spool = dir.join("spool");

    let args = [
        "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
        "--processor-cmd", proc.to_str().unwrap(), "--apply", "--spool", spool.to_str().unwrap(),
    ];
    let (c1, out1, err1) = capture(&dir, &args);
    assert_eq!(c1, 0, "apply spools: {err1}");
    assert!(out1.contains("\"spooled\": 3"), "three records spooled: {out1}");

    // Flush through the real delivery path — offline durability is the
    // spool's job, the server dedupes by event id.
    let (fc, fout, ferr) = capture_env(&dir, &["flush", "--spool", spool.to_str().unwrap(), "--url", &server.rest], &[("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(fc, 0, "flush succeeds: {ferr} {fout}");

    // Records are live in brief and search.
    let (bs, brief) = post(&server.rest, "/v1/brief", "gk-e2e-owner", json!({"project": "proj-a"}));
    assert_eq!(bs, 200);
    let brief_txt = serde_json::to_string(&brief).unwrap();
    assert!(brief_txt.contains("finish migration"), "checkpoint visible in brief");
    let (ss, search) = post(&server.rest, "/v1/search", "gk-e2e-owner", json!({"project": "proj-a", "query": "schema pin regeneration"}));
    assert_eq!(ss, 200);
    let search_txt = serde_json::to_string(&search).unwrap();
    assert!(search_txt.contains("schema pin") || search_txt.contains("regenerat"), "lesson visible in search");

    // Re-run consolidate on identical input + flush: the service must report
    // already_accepted and the brief must not duplicate.
    let (c2, _, _) = capture(&dir, &args);
    assert_eq!(c2, 0);
    let (fc2, fout2, _) = capture_env(&dir, &["flush", "--spool", spool.to_str().unwrap(), "--url", &server.rest], &[("MEM_API_KEY", "gk-e2e-agent")]);
    assert_eq!(fc2, 0);
    assert!(fout2.contains("already") || fout2.contains("0"), "replay deduped: {fout2}");
    let (_, brief2) = post(&server.rest, "/v1/brief", "gk-e2e-owner", json!({"project": "proj-a"}));
    let b2 = serde_json::to_string(&brief2).unwrap();
    assert_eq!(b2.matches("finish migration").count(), 1, "zero duplicate memories: {b2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn consolidate_since_rejects_impossible_calendar_dates() {
    let dir = tmpdir("since-cal");
    let proc = write_mock_processor(&dir, "proc.sh", GOOD_PROPOSAL);
    let input = write_transcript(&dir);
    let empty_src = dir.join("empty-src");
    std::fs::create_dir_all(&empty_src).unwrap();

    // Impossible date on a real file: must exit 2 instead of wrapping Feb 31 into March.
    let (c1, _, e1) = capture(
        &dir,
        &[
            "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
            "--since", "2026-02-31", "--processor-cmd", proc.to_str().unwrap(),
        ],
    );
    assert_eq!(c1, 2, "impossible calendar date must exit 2: {e1}");
    assert!(e1.contains("--since"), "diagnostic must name --since: {e1}");

    // Impossible date on an empty source-dir: eager validation must still exit 2.
    let (c2, _, e2) = capture(
        &dir,
        &[
            "consolidate", "--project", "proj-a", "--source-dir", empty_src.to_str().unwrap(),
            "--since", "2026-02-31", "--processor-cmd", proc.to_str().unwrap(),
        ],
    );
    assert_eq!(c2, 2, "impossible calendar date must exit 2 even on empty source-dir: {e2}");
    assert!(e2.contains("--since"), "diagnostic must name --since: {e2}");

    // Control: real calendar date passes dry-run cleanly.
    let (c3, _, e3) = capture(
        &dir,
        &[
            "consolidate", "--project", "proj-a", "--input", input.to_str().unwrap(),
            "--since", "2020-01-01", "--processor-cmd", proc.to_str().unwrap(),
        ],
    );
    assert_eq!(c3, 0, "valid calendar date must succeed: {e3}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- F1: multiprocess spool durability ----------

/// Spawn a capture child without waiting for it — the concurrency tests
/// need both processes in flight simultaneously to exercise the race.
fn spawn_capture(dir: &Path, args: &[&str]) -> std::process::Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mem-capture"));
    cmd.args(args).current_dir(dir).stdout(Stdio::piped()).stderr(Stdio::piped());
    for k in ["MEM_SPOOL_DIR", "MEM_REST_URL", "MEM_API_KEY", "MEM_OPENAI_COMPAT_URL"] {
        cmd.env_remove(k);
    }
    cmd.spawn().expect("spawn capture child")
}

fn child_output(child: std::process::Child) -> (i32, String, String) {
    let out = child.wait_with_output().expect("wait capture child");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn checkpoint_args<'a>(spool: &'a str, event_id: &'a str, objective: &'a str) -> Vec<&'a str> {
    vec![
        "checkpoint", "--spool", spool, "--project", "proj-race", "--objective", objective,
        "--verification-status", "observed", "--event-id", event_id,
    ]
}

#[test]
fn multiprocess_same_event_id_conflict_never_misacknowledges() {
    // F1 core repro: two independent processes capture the same event id
    // with different payloads into one spool, simultaneously, across many
    // rounds. Before the spool lock, both could pass the absence check and
    // rename over each other — both exited 0 while only one payload
    // survived, a durable acknowledgement of bytes that are not on disk
    // (23/24 wrong under stress). Now: exactly one process may succeed,
    // the loser must fail with the payload-conflict error, and the
    // persisted file must carry EXACTLY the winning process's payload.
    for round in 0..20 {
        let dir = tmpdir(&format!("race{round}"));
        let spool = dir.join("spool");
        let spool_s = spool.to_str().unwrap().to_string();
        let args_a = checkpoint_args(&spool_s, "evt-contended", "payload-alpha");
        let args_b = checkpoint_args(&spool_s, "evt-contended", "payload-beta");
        let a = spawn_capture(&dir, &args_a);
        let b = spawn_capture(&dir, &args_b);
        let (ca, _oa, ea) = child_output(a);
        let (cb, _ob, eb) = child_output(b);
        let successes = [ca, cb].iter().filter(|c| **c == 0).count();
        assert_eq!(successes, 1, "round {round}: exactly one process may win (a={ca} b={cb}; ea={ea} eb={eb})");
        let (loser_err, winner_objective) = if ca == 0 {
            (eb, "payload-alpha")
        } else {
            (ea, "payload-beta")
        };
        assert!(loser_err.contains("different payload"), "round {round}: loser must fail with the payload-conflict error: {loser_err}");
        let on_disk = std::fs::read_to_string(spool.join("events").join("evt-contended.json")).expect("round {round}: winning event on disk");
        let doc: Value = serde_json::from_str(&on_disk).expect("round {round}: on-disk event valid JSON");
        assert_eq!(doc["payload"]["objective"].as_str().unwrap(), winner_objective, "round {round}: disk payload must be exactly the winner's — zero mismatched acknowledgements");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn invalid_utf8_existing_entry_fails_closed_and_preserves_bytes() {
    // F1 fail-closed contract: an existing entry that is not valid UTF-8 is
    // corruption evidence — capture must refuse to overwrite it and the
    // exact original bytes must survive untouched. Before the fix the
    // read_to_string error was swallowed as "file absent" and the rename
    // silently paved over the corruption.
    let dir = tmpdir("utf8");
    let spool = dir.join("spool");
    let events = spool.join("events");
    std::fs::create_dir_all(&events).expect("events dir");
    let raw: [u8; 3] = [0xff, 0xfe, 0x00];
    std::fs::write(events.join("evt-corrupt.json"), raw).expect("plant corrupt entry");
    let spool_s = spool.to_str().unwrap().to_string();
    let args = checkpoint_args(&spool_s, "evt-corrupt", "replacement-payload");
    let (code, _out, err) = capture(&dir, &args);
    assert_eq!(code, 1, "capture over corrupt entry must fail closed: {err}");
    assert!(err.contains("not valid UTF-8") || err.contains("refusing to overwrite"), "error must name the corruption: {err}");
    let after = std::fs::read(events.join("evt-corrupt.json")).expect("entry still present");
    assert_eq!(after, raw, "exact original bytes preserved untouched");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn malformed_json_existing_entry_fails_closed_and_preserves_bytes() {
    // Sibling case: valid UTF-8 but malformed JSON — same fail-closed
    // contract, distinct corruption class.
    let dir = tmpdir("badjson");
    let spool = dir.join("spool");
    let events = spool.join("events");
    std::fs::create_dir_all(&events).expect("events dir");
    let raw = b"{\"event_id\": \"evt-torn\", \"paylo".to_vec();
    std::fs::write(events.join("evt-torn.json"), &raw).expect("plant torn entry");
    let spool_s = spool.to_str().unwrap().to_string();
    let args = checkpoint_args(&spool_s, "evt-torn", "replacement-payload");
    let (code, _out, err) = capture(&dir, &args);
    assert_eq!(code, 1, "capture over malformed entry must fail closed: {err}");
    assert!(err.contains("malformed JSON"), "error must name the corruption class: {err}");
    let after = std::fs::read(events.join("evt-torn.json")).expect("entry still present");
    assert_eq!(after, raw, "exact original bytes preserved untouched");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multiprocess_capture_seq_is_strictly_distinct_across_processes() {
    // F1 allocator repro: N concurrent processes capturing distinct events
    // into one spool must all succeed with pairwise-distinct capture_seq
    // values. Before the lock + durable allocator, concurrent scanners read
    // the same max and tied — collapsing the causal write order flush
    // depends on.
    let dir = tmpdir("seqrace");
    let spool = dir.join("spool");
    let spool_s = spool.to_str().unwrap().to_string();
    let n = 8;
    let mut children = Vec::new();
    for i in 0..n {
        let event_id = format!("evt-seq-{i}");
        let objective = format!("objective-{i}");
        let child = {
            let args = checkpoint_args(&spool_s, &event_id, &objective);
            spawn_capture(&dir, &args)
        };
        children.push((event_id, child));
    }
    let mut seqs = std::collections::HashSet::new();
    for (event_id, child) in children {
        let (code, _out, err) = child_output(child);
        assert_eq!(code, 0, "{event_id} capture must succeed: {err}");
        let on_disk = std::fs::read_to_string(spool.join("events").join(format!("{event_id}.json"))).expect("event on disk");
        let doc: Value = serde_json::from_str(&on_disk).expect("valid JSON");
        let seq = doc["capture_seq"].as_u64().expect("capture_seq present");
        assert!(seqs.insert(seq), "capture_seq {seq} tied across processes — allocator regression");
    }
    assert_eq!(seqs.len(), n, "all {n} capture_seq values strictly distinct");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn facts_profile_failed_extraction_preserves_provider_usage_accounting() {
    // F10 exact repro: the mock provider returns malformed extraction JSON
    // on all 4 retry attempts, each carrying usage prompt_tokens=10 /
    // completion_tokens=2. The extraction must fail — but the cost must
    // NOT vanish: provider_calls 4, prompt_tokens 40, completion_tokens 8.
    // Before the typed ProcessorError, the Err path discarded every token
    // the retry loop had already consumed, so failure-heavy batches
    // misreported as near-free.
    let dir = tmpdir("f10-usage");
    // Valid openai envelope; the extraction payload inside content is
    // truncated JSON — a content fault on every attempt.
    let malformed_content = r#"{\"facts\": [{\"subject\": \"Alice\", \"pred"#;
    let body = format!(
        r#"{{"choices":[{{"message":{{"content":"{malformed_content}"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":10,"completion_tokens":2}}}}"#
    );
    // The mock body must be 'static for the thread-per-connection server;
    // leak is fine in a test process.
    let body_static: &'static str = Box::leak(body.into_boxed_str());
    let (port, _h) = mock_server_once(body_static);
    let session = dir.join("session.json");
    std::fs::write(&session, json!({
        "session_id": "s-f10",
        "occurred_at": "2026-01-02",
        "passages": [{"passage_id": "rev-f10#p1", "text": "Alice lives in Paris."}],
    }).to_string()).unwrap();
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let (code, out, err) = capture(&dir, &[
        "consolidate", "--project", "proj-a", "--profile", "facts",
        "--input", session.to_str().unwrap(),
        "--openai-compat-url", &url, "--model", "test-model",
    ]);
    assert_ne!(code, 0, "all-attempts-malformed extraction must fail: {err}\n{out}");
    let report: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("summary json parses: {e}\n{out}\n{err}"));
    assert_eq!(report["sessions_failed"], json!(1), "one session failed: {report}");
    assert_eq!(report["provider_calls"], json!(4), "all 4 retry attempts count: {report}");
    assert_eq!(report["token_usage"]["prompt_tokens"], json!(40), "prompt tokens preserved across failure: {report}");
    assert_eq!(report["token_usage"]["completion_tokens"], json!(8), "completion tokens preserved across failure: {report}");
    let _ = std::fs::remove_dir_all(&dir);
}
