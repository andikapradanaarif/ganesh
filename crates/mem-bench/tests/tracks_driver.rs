//! R1/R2/R3 regression tests for the experiment driver and model-bench role
//! isolation — lightweight, zero model weights required, CI-safe.
//!
//! R1/R2: the stage1-1c driver must propagate migration failures and the
//! exact per-arm candidate directory. Verified with stub `cargo`/`mem-bench`
//! executables injected via PATH and MEM_TRACKS_* overrides, so no real
//! models, no real compilation and no fixtures are involved.
//!
//! R3: `mem-bench model-bench --only <role>` must never touch excluded-role
//! model directories — verified by pointing every excluded role at a
//! poisonous invalid manifest that screams on stderr if it is ever loaded.

use std::process::Command;

fn write_executable(path: &std::path::Path, body: &str) {
    std::fs::write(path, body).expect("write stub");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
}

/// Stub mem-bench: satisfies the driver's artifact discipline (writes --out
/// json artifacts, prints non-empty stdout) and reproduces the frozen gate
/// exit paths from its arguments alone.
const STUB_BENCH: &str = r#"#!/usr/bin/env bash
out=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--out" ]; then out="$a"; fi
  prev="$a"
done
if [ -n "$out" ]; then echo '{"incomplete":false}' > "$out"; fi
echo '{"incomplete":false}'
case "$*" in
  *incomplete.questions*) exit 3;;
  *fail.questions*) exit 1;;
esac
exit 0
"#;

/// Stub cargo: records its invocation and the migration-critical environment
/// to $STUB_LOG, emits the live-migration proof line carrying the exact
/// candidate dir it received (when STUB_CARGO_PROOF=1), exits STUB_CARGO_EXIT.
const STUB_CARGO: &str = r#"#!/usr/bin/env bash
{
  echo "invoked args=$*"
  echo "MEM_REQUIRE_LIVE_MIGRATION=${MEM_REQUIRE_LIVE_MIGRATION:-unset}"
  echo "MEM_LIVE_MIGRATION_CANDIDATE_DIR=${MEM_LIVE_MIGRATION_CANDIDATE_DIR:-unset}"
} >> "${STUB_LOG:?STUB_LOG must be set}"
if [ "${STUB_CARGO_PROOF:-0}" = "1" ]; then
  echo "live migration proof: bge(a32df1e962aa, dim 384) -> candidate(f00df00d1234, dim 256) at ${MEM_LIVE_MIGRATION_CANDIDATE_DIR} — verified"
fi
echo "test result: ok"
exit "${STUB_CARGO_EXIT:-0}"
"#;

struct DriverRig {
    _tmp: tempfile::TempDir,
    out: std::path::PathBuf,
    log: std::path::PathBuf,
    stubdir: std::path::PathBuf,
}

fn rig(test_name: &str) -> DriverRig {
    let tmp = tempfile::tempdir().expect("tempdir");
    let stubdir = tmp.path().join("bin");
    std::fs::create_dir_all(&stubdir).expect("mkdir bin");
    write_executable(&stubdir.join("cargo"), STUB_CARGO);
    let bench = tmp.path().join("stub-bench");
    write_executable(&bench, STUB_BENCH);
    let out = tmp.path().join("results");
    std::fs::create_dir_all(&out).expect("mkdir out");
    let log = tmp.path().join(format!("{test_name}.log"));
    DriverRig { _tmp: tmp, out, log, stubdir }
}

fn run_driver(rig: &DriverRig, extra_args: &[String], extra_env: &[(&str, &str)]) -> std::process::Output {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/run-stage1-1c-tracks.sh");
    let mut cmd = Command::new("bash");
    cmd.arg(script)
        .arg("t5")
        .arg("stubtest")
        .args(extra_args)
        // The driver runs `cargo` by bare name: stub PATH wins.
        .env("PATH", format!("{}:{}", rig.stubdir.display(), std::env::var("PATH").unwrap_or_default()))
        .env("MEM_TRACKS_OUT", &rig.out)
        .env("MEM_TRACKS_BENCH", rig._tmp.path().join("stub-bench"))
        .env("STUB_LOG", &rig.log)
        // A hermetic CWD: the script's relative fixture paths only matter for
        // the REAL bench; the stubs never touch them.
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn driver")
}

/// R1: a failing migration step (cargo test exits 1) MUST fail the driver
/// non-zero — and the stub cargo must actually have been invoked (no skipped
/// step masquerading as a pass).
#[test]
fn r1_driver_fails_nonzero_when_migration_test_fails() {
    let rig = rig("r1");
    let cand = rig._tmp.path().join("fake-cand");
    std::fs::create_dir_all(&cand).expect("mkdir cand");
    let output = run_driver(
        &rig,
        &[format!("MEM_EMBEDDER_MODEL_DIR={}", cand.display())],
        &[("STUB_CARGO_EXIT", "1"), ("STUB_CARGO_PROOF", "0")],
    );
    assert!(
        !output.status.success(),
        "driver must exit non-zero when the migration test fails — stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let log = std::fs::read_to_string(&rig.log).expect("stub cargo must have been invoked — log missing");
    assert!(log.contains("--test embedding_migration_live"), "migration test invocation missing: {log}");
}

/// R2: the exact per-arm candidate directory must propagate into the
/// migration certification — the driver passes it as
/// MEM_LIVE_MIGRATION_CANDIDATE_DIR with MEM_REQUIRE_LIVE_MIGRATION=1, and the
/// stdout artifact preserves the proof line carrying that canonical path.
#[test]
fn r2_driver_propagates_exact_candidate_dir() {
    let rig = rig("r2");
    let cand = rig._tmp.path().join("fake-leaf-256");
    std::fs::create_dir_all(&cand).expect("mkdir cand");
    let canonical = std::fs::canonicalize(&cand).expect("canonicalize");
    let output = run_driver(
        &rig,
        &[format!("MEM_EMBEDDER_MODEL_DIR={}", cand.display())],
        &[("STUB_CARGO_EXIT", "0"), ("STUB_CARGO_PROOF", "1")],
    );
    assert!(
        output.status.success(),
        "driver must exit 0 when every step succeeds — stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let log = std::fs::read_to_string(&rig.log).expect("stub cargo log");
    assert!(
        log.contains("MEM_REQUIRE_LIVE_MIGRATION=1"),
        "required-mode env missing: {log}"
    );
    assert!(
        log.contains(&format!("MEM_LIVE_MIGRATION_CANDIDATE_DIR={}", canonical.display())),
        "exact canonicalized candidate dir not propagated: {log}"
    );
    let stdout_artifact = rig.out.join("migration-stubtest.stdout");
    let preserved = std::fs::read_to_string(&stdout_artifact).expect("migration stdout artifact must exist");
    assert!(preserved.contains("live migration proof:"), "proof line missing from artifact");
    assert!(
        preserved.contains(&canonical.display().to_string()),
        "artifact must preserve the resolved candidate dir"
    );
}

/// R2 negative control: with no candidate resolvable (baseline arm env), the
/// driver must fail loudly rather than silently certify leaf-ir-768.
#[test]
fn r2_driver_fails_loudly_without_any_candidate() {
    let rig = rig("r2neg");
    let output = run_driver(&rig, &[], &[("STUB_CARGO_EXIT", "0"), ("STUB_CARGO_PROOF", "1")]);
    assert!(
        !output.status.success(),
        "driver must fail when no migration candidate is resolvable — stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !rig.log.exists(),
        "cargo must never run when no candidate resolves — a silent leaf-ir-768 certification"
    );
}

/// R7: an inherited MEM_LIVE_MIGRATION_CANDIDATE_DIR in the parent shell
/// MUST be cleared before Track 5 parses its explicit experiment arguments,
/// so a stale outer override can neither hijack a different requested arm
/// nor mask a missing candidate, while an explicit t5 CLI override still
/// takes precedence as intended.
#[test]
fn r7_inherited_migration_candidate_env_cannot_override_experiment() {
    // Case 1: inherited stale-768 + requested arm-256 -> certifies arm-256.
    {
        let rig = rig("r7_arm");
        let stale = rig._tmp.path().join("stale-leaf-768");
        let arm = rig._tmp.path().join("arm-leaf-256");
        std::fs::create_dir_all(&stale).expect("mkdir stale");
        std::fs::create_dir_all(&arm).expect("mkdir arm");
        let stale_str = stale.to_string_lossy().into_owned();
        let arm_canon = std::fs::canonicalize(&arm).expect("canonicalize arm");
        let output = run_driver(
            &rig,
            &[format!("MEM_EMBEDDER_MODEL_DIR={}", arm.display())],
            &[
                ("MEM_LIVE_MIGRATION_CANDIDATE_DIR", &stale_str),
                ("STUB_CARGO_EXIT", "0"),
                ("STUB_CARGO_PROOF", "1"),
            ],
        );
        assert!(
            output.status.success(),
            "driver must succeed for explicit arm-256 despite inherited override — stdout: {} stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let log = std::fs::read_to_string(&rig.log).expect("stub cargo log");
        assert!(
            log.contains(&format!("MEM_LIVE_MIGRATION_CANDIDATE_DIR={}", arm_canon.display())),
            "driver must certify requested arm-256, not inherited stale-768: {log}"
        );
    }

    // Case 2: inherited stale-768 + no candidate arg -> fails loudly, zero cargo runs.
    {
        let rig = rig("r7_none");
        let stale = rig._tmp.path().join("stale-leaf-768");
        std::fs::create_dir_all(&stale).expect("mkdir stale");
        let stale_str = stale.to_string_lossy().into_owned();
        let output = run_driver(
            &rig,
            &[],
            &[
                ("MEM_LIVE_MIGRATION_CANDIDATE_DIR", &stale_str),
                ("STUB_CARGO_EXIT", "0"),
                ("STUB_CARGO_PROOF", "1"),
            ],
        );
        assert!(
            !output.status.success(),
            "driver must fail loudly when no candidate arg is supplied, even with inherited env — stdout: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            !rig.log.exists(),
            "cargo must not execute using an inherited MEM_LIVE_MIGRATION_CANDIDATE_DIR"
        );
    }

    // Case 3: inherited stale-768 + explicit CLI MEM_LIVE_MIGRATION_CANDIDATE_DIR=arm-384 -> certifies arm-384.
    {
        let rig = rig("r7_explicit");
        let stale = rig._tmp.path().join("stale-leaf-768");
        let arm_embed = rig._tmp.path().join("arm-leaf-256");
        let explicit = rig._tmp.path().join("explicit-leaf-384");
        std::fs::create_dir_all(&stale).expect("mkdir stale");
        std::fs::create_dir_all(&arm_embed).expect("mkdir arm_embed");
        std::fs::create_dir_all(&explicit).expect("mkdir explicit");
        let stale_str = stale.to_string_lossy().into_owned();
        let explicit_canon = std::fs::canonicalize(&explicit).expect("canonicalize explicit");
        let output = run_driver(
            &rig,
            &[
                format!("MEM_EMBEDDER_MODEL_DIR={}", arm_embed.display()),
                format!("MEM_LIVE_MIGRATION_CANDIDATE_DIR={}", explicit.display()),
            ],
            &[
                ("MEM_LIVE_MIGRATION_CANDIDATE_DIR", &stale_str),
                ("STUB_CARGO_EXIT", "0"),
                ("STUB_CARGO_PROOF", "1"),
            ],
        );
        assert!(
            output.status.success(),
            "explicit CLI MEM_LIVE_MIGRATION_CANDIDATE_DIR must succeed — stdout: {} stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let log = std::fs::read_to_string(&rig.log).expect("stub cargo log");
        assert!(
            log.contains(&format!("MEM_LIVE_MIGRATION_CANDIDATE_DIR={}", explicit_canon.display())),
            "explicit CLI migration candidate must win: {log}"
        );
    }
}

/// R3 sentinel: `model-bench --only <role>` must never touch excluded-role
/// model directories. Every excluded role points at a directory whose ONLY
/// content is a broken mem_model.json — any load attempt screams
/// "<role> manifest invalid — refusing to load" on stderr. The wanted role
/// is pointed at a nonexistent dir so the bench exits fast (missing role),
/// keeping the test weightless and CI-safe.
#[test]
fn r3_only_role_never_touches_excluded_role_manifests() {
    let bin = env!("CARGO_BIN_EXE_mem-bench");
    for only in ["embed", "rerank", "qa"] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let poison = |name: &str| -> String {
            let d = tmp.path().join(name);
            std::fs::create_dir_all(&d).expect("mkdir");
            std::fs::write(d.join("mem_model.json"), b"{ this is not valid json").expect("poison");
            d.to_string_lossy().into_owned()
        };
        let missing = tmp.path().join("missing-role-dir");
        let mut cmd = Command::new(bin);
        cmd.args(["model-bench", "--only", only, "--warmup", "0", "--reps", "1"]);
        // Every role EXCLUDED by --only gets the poison; the wanted role is
        // absent entirely so no weights are ever needed.
        if only != "embed" {
            cmd.env("MEM_EMBEDDER_MODEL_DIR", poison("embed-poison"));
        } else {
            cmd.env("MEM_EMBEDDER_MODEL_DIR", &missing);
        }
        if only != "rerank" {
            cmd.env("MEM_RERANKER_MODEL_DIR", poison("rerank-poison"));
            cmd.env("MEM_RERANK_FAST_MODEL_DIR", poison("fast-poison"));
        } else {
            cmd.env("MEM_RERANKER_MODEL_DIR", &missing);
        }
        if only != "qa" {
            cmd.env("MEM_QA_VERIFIER_MODEL_DIR", poison("qa-poison"));
        } else {
            cmd.env("MEM_QA_VERIFIER_MODEL_DIR", &missing);
        }
        let output = cmd.output().expect("spawn model-bench");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("manifest invalid") && !stderr.contains("refusing to load"),
            "--only {only} touched an excluded-role model directory — stderr: {stderr}"
        );
    }
}
