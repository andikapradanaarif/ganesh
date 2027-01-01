#!/usr/bin/env bash
# PR 1C controlled offline experiment driver — see
# evaluations/EVALUATION-stage1-1c-models.md for the decision record.
#
# Every run enforces MEM_REQUIRE_*=1 (silent fallback impossible) and writes
# artifacts under .local/stage1-1c-results/ (gitignored scratch — the eval doc
# records the metrics, not the raw artifacts).
#
# usage: bash scripts/run-stage1-1c-tracks.sh <phase>
#   probe-dev <armdir> <label>      — dev.v1 calibration probe
#   t1-probe <armdir> <label>       — Track 1 embedder probe suite
#   t1-run <armdir> <label>         — Track 1 embedder end-to-end suite
#   t3-probe <qadir> <label>        — Track 3 QA probe suite (strict top_k=3)
#   t3-run <qadir> <label>          — Track 3 QA end-to-end suite
#   t4 <label> [env assignments...] — Track 4 conversational/multihop
#   t5 <label> [env assignments...] — Track 5 certification/lifecycle
#   bench <label> [env assignments] — model-bench latency measurement
# Model dirs are passed as MEM_*_MODEL_DIR environment overrides; empty string
# means the certified baseline fixture — the inherited shell environment is
# ALWAYS cleared first so "" can never accidentally pick up an outer override.
#
# Failure discipline: every invocation goes through run_expect, which
# validates the exit code against an explicit allowlist AND requires the
# expected artifact to exist non-empty. Any violation makes the driver
# itself exit non-zero — a missing model, a usage error (exit 2) or an
# INCOMPLETE gate run (exit 3 where unallowed) can never masquerade as a
# successful measurement.

set -u
OUT="${MEM_TRACKS_OUT:-.local/stage1-1c-results}"
mkdir -p "$OUT"
export MEM_REQUIRE_EMBEDDER=1 MEM_REQUIRE_RERANKER=1 MEM_REQUIRE_QA_VERIFIER=1
BENCH="${MEM_TRACKS_BENCH:-target/release/mem-bench}"

# Certified-baseline isolation: clear ALL inherited model and migration
# overrides BEFORE any phase applies its own arguments, so passing ""
# deterministically selects the certified baseline fixture and a stale shell
# MEM_LIVE_MIGRATION_CANDIDATE_DIR can never hijack Track 5 certification.
unset MEM_EMBEDDER_MODEL_DIR MEM_RERANKER_MODEL_DIR MEM_QA_VERIFIER_MODEL_DIR MEM_LIVE_MIGRATION_CANDIDATE_DIR || true

FAILURES=0

# run_expect <allowed_rc_csv> <required_artifact> <label> <stdout_file> <stderr_file> -- <cmd...>
#   1. removes any stale artifact first (a stale file can never impersonate
#      a fresh result),
#   2. runs the command capturing the real exit code (stdout/stderr go to the
#      explicit files so this helper's own diagnostics stay visible),
#   3. validates the exit code against the comma-separated allowlist,
#   4. requires the artifact to exist and be non-empty,
#   5. for `bench run` stdout JSON artifacts (outside gate-incomplete arms),
#      requires "incomplete":false in the final JSON object.
run_expect() {
  local allowed="$1" artifact="$2" label="$3" stdout_file="$4" stderr_file="$5"
  shift 5
  [ "${1:-}" = "--" ] || { echo "run_expect $label: missing -- separator" >&2; FAILURES=$((FAILURES+1)); return 1; }
  shift
  if [ -n "$artifact" ] && [ -e "$artifact" ]; then
    rm -f "$artifact"
  fi
  "$@" >"$stdout_file" 2>"$stderr_file"
  local rc=$?
  echo "$label exit=$rc"
  local ok=0
  case ",$allowed," in
    *",$rc,"*) ok=1 ;;
  esac
  if [ "$ok" != "1" ]; then
    echo "run_expect $label: exit $rc not in allowed set {$allowed}" >&2
    FAILURES=$((FAILURES+1))
    return 1
  fi
  if [ -n "$artifact" ]; then
    if [ ! -s "$artifact" ]; then
      echo "run_expect $label: required artifact $artifact missing or empty" >&2
      FAILURES=$((FAILURES+1))
      return 1
    fi
    case "$artifact" in
      *run-*.stdout.json)
        # end-to-end run artifacts must not silently be INCOMPLETE unless the
        # incomplete exit path (3) was explicitly allowed for this invocation.
        case ",$allowed," in
          *",3,"*) ;;
          *)
            if grep -q '"incomplete":true' "$artifact" 2>/dev/null || grep -q '"incomplete": true' "$artifact" 2>/dev/null; then
              echo "run_expect $label: artifact reports incomplete=true but exit-3 was not allowed" >&2
              FAILURES=$((FAILURES+1))
              return 1
            fi
            ;;
        esac
        ;;
    esac
  fi
  return 0
}

finish() {
  if [ "$FAILURES" -gt 0 ]; then
    echo "driver: $FAILURES invalid/failed invocation(s) — FAILING" >&2
    exit 1
  fi
  exit 0
}

probe_suite() {
  # $1 label prefix; uses current env of this shell
  local label="$1"
  run_expect 0 "$OUT/probe-dev-$label.json" "probe-dev-$label" /dev/null "$OUT/probe-dev-$label.err" -- \
    $BENCH probe --questions fixtures/questions/dev.v1.json --corpus fixtures/corpus --json "$OUT/probe-dev-$label.json"
  run_expect 0 "$OUT/probe-semxfer-$label.json" "probe-semxfer-$label" /dev/null "$OUT/probe-semxfer-$label.err" -- \
    $BENCH probe --questions fixtures/sem-xfer-v2/key.json --corpus fixtures/sem-xfer-v2 --json "$OUT/probe-semxfer-$label.json"
  run_expect 0 "$OUT/probe-v6core-$label.json" "probe-v6core-$label" /dev/null "$OUT/probe-v6core-$label.err" -- \
    $BENCH probe --questions fixtures/corpus-v6-core/key.v6-core.json --corpus fixtures/corpus-v6-core --json "$OUT/probe-v6core-$label.json"
  run_expect 0 "$OUT/probe-v4-$label.json" "probe-v4-$label" /dev/null "$OUT/probe-v4-$label.err" -- \
    $BENCH probe --questions fixtures/corpus-v4/key.v4.json --corpus fixtures/corpus-v4 --json "$OUT/probe-v4-$label.json"
}

run_suite() {
  # $1 label; $2.. suite list (name:questions:corpus[:mode])
  # Suites whose frozen scoring-spec predates the v1 gate spec or carries
  # mismatched roster denominators (sem-xfer-v2, qa-xfer-v1, acc-xfer-v*)
  # run in --mode dev: comparison across arms stays apples-to-apples while
  # the spec parse error cannot masquerade as an INCOMPLETE result.
  # Exit-code discipline: probes/dev/lifecycle must exit 0; formal gate runs
  # allow 0 (PASS) or 1 (quality FAIL — a valid measurement!) but NEVER 2
  # (usage/missing model) or 3 (INCOMPLETE).
  local label="$1"; shift
  for spec in "$@"; do
    local name="${spec%%:*}"; local rest="${spec#*:}"
    local q="${rest%%:*}"; local tail="${rest#*:}"
    local c="${tail%%:*}"; local mode="gate"
    case "$tail" in
      *:*) mode="${tail##*:}" ;;
    esac
    if [ "$mode" = "dev" ]; then
  run_expect 0 "$OUT/run-$name-$label.stdout.json" "run-$name-$label" "$OUT/run-$name-$label.stdout.json" "$OUT/run-$name-$label.err" -- \
        $BENCH run --questions "$q" --corpus "$c" --mode dev --report "$OUT/run-$name-$label.md"
    else
  run_expect 0,1 "$OUT/run-$name-$label.stdout.json" "run-$name-$label" "$OUT/run-$name-$label.stdout.json" "$OUT/run-$name-$label.err" -- \
        $BENCH run --questions "$q" --corpus "$c" --report "$OUT/run-$name-$label.md"
    fi
  done
}

phase="$1"; shift || true

case "$phase" in
  probe-dev)
    if [ -n "${1:-}" ]; then export MEM_EMBEDDER_MODEL_DIR="$1"; fi
  run_expect 0 "$OUT/probe-dev-$2.json" "probe-dev-$2" /dev/null "$OUT/probe-dev-$2.err" -- \
      $BENCH probe --questions fixtures/questions/dev.v1.json --corpus fixtures/corpus --json "$OUT/probe-dev-$2.json"
    ;;
  t1-probe)
    if [ -n "${1:-}" ]; then export MEM_EMBEDDER_MODEL_DIR="$1"; fi
    probe_suite "$2"
    ;;
  t1-run)
    if [ -n "${1:-}" ]; then export MEM_EMBEDDER_MODEL_DIR="$1"; fi
    run_suite "$2" \
      "v6core:fixtures/corpus-v6-core/key.v6-core.json:fixtures/corpus-v6-core" \
      "v4:fixtures/corpus-v4/key.v4.json:fixtures/corpus-v4" \
      "semxfer:fixtures/sem-xfer-v2/key.json:fixtures/sem-xfer-v2:dev" \
      "v6broad:fixtures/corpus-v6-broad/key.v6-broad.json:fixtures/corpus-v6-broad"
    ;;
  t3-probe)
    if [ -n "${1:-}" ]; then export MEM_QA_VERIFIER_MODEL_DIR="$1"; fi
  run_expect 0 "$OUT/probe-qaxfer-$2.json" "probe-qaxfer-$2" /dev/null "$OUT/probe-qaxfer-$2.err" -- \
      $BENCH probe --questions fixtures/qa-xfer-v1/key.json --corpus fixtures/qa-xfer-v1 --json "$OUT/probe-qaxfer-$2.json"
  run_expect 0 "$OUT/probe-v6core-$2.json" "probe-v6core-$2" /dev/null "$OUT/probe-v6core-$2.err" -- \
      $BENCH probe --questions fixtures/corpus-v6-core/key.v6-core.json --corpus fixtures/corpus-v6-core --json "$OUT/probe-v6core-$2.json"
  run_expect 0 "$OUT/probe-v4-$2.json" "probe-v4-$2" /dev/null "$OUT/probe-v4-$2.err" -- \
      $BENCH probe --questions fixtures/corpus-v4/key.v4.json --corpus fixtures/corpus-v4 --json "$OUT/probe-v4-$2.json"
  run_expect 0 "$OUT/probe-v6broad-$2.json" "probe-v6broad-$2" /dev/null "$OUT/probe-v6broad-$2.err" -- \
      $BENCH probe --questions fixtures/corpus-v6-broad/key.v6-broad.json --corpus fixtures/corpus-v6-broad --json "$OUT/probe-v6broad-$2.json"
    ;;
  t3-run)
    if [ -n "${1:-}" ]; then export MEM_QA_VERIFIER_MODEL_DIR="$1"; fi
    run_suite "$2" \
      "qaxfer:fixtures/qa-xfer-v1/key.json:fixtures/qa-xfer-v1:dev" \
      "v6core:fixtures/corpus-v6-core/key.v6-core.json:fixtures/corpus-v6-core" \
      "v4:fixtures/corpus-v4/key.v4.json:fixtures/corpus-v4" \
      "v6broad:fixtures/corpus-v6-broad/key.v6-broad.json:fixtures/corpus-v6-broad" \
      "accv6:fixtures/acc-xfer-v6/key.json:fixtures/acc-xfer-v6:dev" \
      "accv7:fixtures/acc-xfer-v7/key.json:fixtures/acc-xfer-v7:dev"
    ;;
  t4)
    label="$1"; shift
    for kv in "$@"; do export "$kv"; done
  run_expect 0 "$OUT/locomo-legacy-$label.json" "locomo-legacy-$label" "$OUT/locomo-legacy-$label.stdout" "$OUT/locomo-legacy-$label.err" -- \
      $BENCH locomo --data fixtures/benchmarks/locomo10.json --conversations 2 --top-k 10 --out "$OUT/locomo-legacy-$label.json"
  run_expect 0 "$OUT/locomo-adaptive-$label.json" "locomo-adaptive-$label" "$OUT/locomo-adaptive-$label.stdout" "$OUT/locomo-adaptive-$label.err" -- \
      $BENCH locomo --data fixtures/benchmarks/locomo10.json --conversations 2 --top-k 10 --search-mode adaptive --max-tier L4 --out "$OUT/locomo-adaptive-$label.json"
  run_expect 0 "$OUT/multihop-$label.json" "multihop-$label" "$OUT/multihop-$label.stdout" "$OUT/multihop-$label.err" -- \
      $BENCH multihop-probe --out "$OUT/multihop-$label.json"
    ;;
  t5)
    label="$1"; shift
    for kv in "$@"; do export "$kv"; done
    # frozen gate fixtures: pass must exit 0, fail must exit 1, incomplete
    # must exit 3 — each pinned to its exact predeclared exit path.
  run_expect 0 "$OUT/gate-pass-$label.stdout.json" "gate-pass-$label" "$OUT/gate-pass-$label.stdout.json" "$OUT/gate-pass-$label.err" -- \
      $BENCH run --questions fixtures/gate/pass.questions.json --report "$OUT/gate-pass-$label.md"
  run_expect 1 "$OUT/gate-fail-$label.stdout.json" "gate-fail-$label" "$OUT/gate-fail-$label.stdout.json" "$OUT/gate-fail-$label.err" -- \
      $BENCH run --questions fixtures/gate/fail.questions.json --report "$OUT/gate-fail-$label.md"
  run_expect 3 "$OUT/gate-incomplete-$label.stdout.json" "gate-incomplete-$label" "$OUT/gate-incomplete-$label.stdout.json" "$OUT/gate-incomplete-$label.err" -- \
      $BENCH run --questions fixtures/gate/incomplete.questions.json --report "$OUT/gate-incomplete-$label.md"
    # lifecycle suites
  run_expect 0 "$OUT/m2lifecycle-$label.stdout" "m2lifecycle-$label" "$OUT/m2lifecycle-$label.stdout" "$OUT/m2lifecycle-$label.err" -- \
      $BENCH lifecycle --corpus fixtures/m2-lifecycle
  run_expect 0 "$OUT/stale-$label.json" "stale-$label" "$OUT/stale-$label.stdout" "$OUT/stale-$label.err" -- \
      $BENCH stale --out "$OUT/stale-$label.json"
  run_expect 0 "$OUT/memorylifecycle-$label.json" "memorylifecycle-$label" "$OUT/memorylifecycle-$label.stdout" "$OUT/memorylifecycle-$label.err" -- \
      $BENCH memory-lifecycle --out "$OUT/memorylifecycle-$label.json"
    # real-model migration proof — REQUIRED here: a missing candidate fails
    # loudly instead of silently skipping. The candidate resolves explicitly:
    # MEM_LIVE_MIGRATION_CANDIDATE_DIR wins, then a non-baseline
    # MEM_EMBEDDER_MODEL_DIR — NEVER a silent fallthrough to leaf-ir-768,
    # which would certify the wrong model under the wrong label.
    mig_cand_dir=""
    if [ -n "${MEM_LIVE_MIGRATION_CANDIDATE_DIR:-}" ]; then
      if [ -d "${MEM_LIVE_MIGRATION_CANDIDATE_DIR}" ]; then
        mig_cand_dir="$(cd "${MEM_LIVE_MIGRATION_CANDIDATE_DIR}" && pwd -P)"
      else
        echo "migration-$label: MEM_LIVE_MIGRATION_CANDIDATE_DIR=${MEM_LIVE_MIGRATION_CANDIDATE_DIR} is not a directory" >&2
        FAILURES=$((FAILURES+1))
      fi
    elif [ -n "${MEM_EMBEDDER_MODEL_DIR:-}" ]; then
      baseline_canon="$(cd fixtures/embedder-model && pwd -P)"
      if [ -d "${MEM_EMBEDDER_MODEL_DIR}" ]; then
        cand_canon="$(cd "${MEM_EMBEDDER_MODEL_DIR}" && pwd -P)"
        if [ "$cand_canon" != "$baseline_canon" ]; then
          mig_cand_dir="$cand_canon"
        fi
      else
        echo "migration-$label: MEM_EMBEDDER_MODEL_DIR=${MEM_EMBEDDER_MODEL_DIR} is not a directory" >&2
        FAILURES=$((FAILURES+1))
      fi
    fi
    if [ -z "$mig_cand_dir" ] && [ -z "${MEM_LIVE_MIGRATION_CANDIDATE_DIR:-}" ]; then
      echo "migration-$label: no migration candidate resolved — set MEM_LIVE_MIGRATION_CANDIDATE_DIR or a non-baseline MEM_EMBEDDER_MODEL_DIR; refusing to silently certify the leaf-ir-768 default" >&2
      FAILURES=$((FAILURES+1))
    fi
    if [ -n "$mig_cand_dir" ]; then
      run_expect 0 "$OUT/migration-$label.stdout" "migration-$label" "$OUT/migration-$label.stdout" "$OUT/migration-$label.err" -- \
        env MEM_REQUIRE_LIVE_MIGRATION=1 MEM_LIVE_MIGRATION_CANDIDATE_DIR="$mig_cand_dir" \
        cargo test --release -p mem-core --test embedding_migration_live -- --nocapture
      if [ -s "$OUT/migration-$label.stdout" ]; then
        if ! grep -q "live migration proof:" "$OUT/migration-$label.stdout"; then
          echo "migration-$label: stdout artifact missing the live migration proof line — certification never happened" >&2
          FAILURES=$((FAILURES+1))
        elif ! grep -qF -- "$mig_cand_dir" "$OUT/migration-$label.stdout"; then
          echo "migration-$label: stdout proof line does not carry the resolved candidate dir $mig_cand_dir — wrong model certified" >&2
          FAILURES=$((FAILURES+1))
        fi
      fi
    fi
    ;;
  bench)
    label="$1"; shift
    for kv in "$@"; do export "$kv"; done
  run_expect 0 "$OUT/model-bench-$label.json" "model-bench-$label" "$OUT/model-bench-$label.stdout.json" "$OUT/model-bench-$label.err" -- \
      $BENCH model-bench --out "$OUT/model-bench-$label.json"
    ;;
  *)
    echo "unknown phase: $phase" >&2
    exit 2
    ;;
esac

finish
