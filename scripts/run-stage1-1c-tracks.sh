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
#   bench <label> [env assignments] — model-bench latency measurement
# Model dirs are passed as MEM_*_MODEL_DIR environment overrides; empty string
# means the certified baseline fixture.

set -u
OUT=.local/stage1-1c-results
mkdir -p "$OUT"
export MEM_REQUIRE_EMBEDDER=1 MEM_REQUIRE_RERANKER=1 MEM_REQUIRE_QA_VERIFIER=1
BENCH=target/release/mem-bench

phase="$1"; shift || true

probe_suite() {
  # $1 label prefix; uses current env of this shell
  local label="$1"
  $BENCH probe --questions fixtures/questions/dev.v1.json --corpus fixtures/corpus --json "$OUT/probe-dev-$label.json" >/dev/null 2>"$OUT/probe-dev-$label.err"
  echo "probe-dev-$label exit=$?"
  $BENCH probe --questions fixtures/sem-xfer-v2/key.json --corpus fixtures/sem-xfer-v2 --json "$OUT/probe-semxfer-$label.json" >/dev/null 2>"$OUT/probe-semxfer-$label.err"
  echo "probe-semxfer-$label exit=$?"
  $BENCH probe --questions fixtures/corpus-v6-core/key.v6-core.json --corpus fixtures/corpus-v6-core --json "$OUT/probe-v6core-$label.json" >/dev/null 2>"$OUT/probe-v6core-$label.err"
  echo "probe-v6core-$label exit=$?"
  $BENCH probe --questions fixtures/corpus-v4/key.v4.json --corpus fixtures/corpus-v4 --json "$OUT/probe-v4-$label.json" >/dev/null 2>"$OUT/probe-v4-$label.err"
  echo "probe-v4-$label exit=$?"
}

run_suite() {
  # $1 label; $2.. suite list (name:questions:corpus[:mode])
  # Suites whose frozen scoring-spec predates the v1 gate spec or carries
  # mismatched roster denominators (sem-xfer-v2, qa-xfer-v1, acc-xfer-v*)
  # run in --mode dev: comparison across arms stays apples-to-apples while
  # the spec parse error cannot masquerade as an INCOMPLETE result.
  local label="$1"; shift
  for spec in "$@"; do
    local name="${spec%%:*}"; local rest="${spec#*:}"
    local q="${rest%%:*}"; local tail="${rest#*:}"
    local c="${tail%%:*}"; local mode="gate"
    case "$tail" in
      *:*) mode="${tail##*:}" ;;
    esac
    # suites without explicit mode keep gate; explicit dev overrides
    if [ "$mode" = "dev" ]; then
      $BENCH run --questions "$q" --corpus "$c" --mode dev --report "$OUT/run-$name-$label.md" >"$OUT/run-$name-$label.stdout.json" 2>"$OUT/run-$name-$label.err"
    else
      $BENCH run --questions "$q" --corpus "$c" --report "$OUT/run-$name-$label.md" >"$OUT/run-$name-$label.stdout.json" 2>"$OUT/run-$name-$label.err"
    fi
    echo "run-$name-$label exit=$?"
  done
}

case "$phase" in
  probe-dev)
    if [ -n "$1" ]; then export MEM_EMBEDDER_MODEL_DIR="$1"; fi
    $BENCH probe --questions fixtures/questions/dev.v1.json --corpus fixtures/corpus --json "$OUT/probe-dev-$2.json" >/dev/null 2>"$OUT/probe-dev-$2.err"
    echo "probe-dev-$2 exit=$?"
    ;;
  t1-probe)
    if [ -n "$1" ]; then export MEM_EMBEDDER_MODEL_DIR="$1"; fi
    probe_suite "$2"
    ;;
  t1-run)
    if [ -n "$1" ]; then export MEM_EMBEDDER_MODEL_DIR="$1"; fi
    run_suite "$2" \
      "v6core:fixtures/corpus-v6-core/key.v6-core.json:fixtures/corpus-v6-core" \
      "v4:fixtures/corpus-v4/key.v4.json:fixtures/corpus-v4" \
      "semxfer:fixtures/sem-xfer-v2/key.json:fixtures/sem-xfer-v2:dev" \
      "v6broad:fixtures/corpus-v6-broad/key.v6-broad.json:fixtures/corpus-v6-broad"
    ;;
  t3-probe)
    if [ -n "$1" ]; then export MEM_QA_VERIFIER_MODEL_DIR="$1"; fi
    $BENCH probe --questions fixtures/qa-xfer-v1/key.json --corpus fixtures/qa-xfer-v1 --json "$OUT/probe-qaxfer-$2.json" >/dev/null 2>"$OUT/probe-qaxfer-$2.err"
    echo "probe-qaxfer-$2 exit=$?"
    $BENCH probe --questions fixtures/corpus-v6-core/key.v6-core.json --corpus fixtures/corpus-v6-core --json "$OUT/probe-v6core-$2.json" >/dev/null 2>"$OUT/probe-v6core-$2.err"
    echo "probe-v6core-$2 exit=$?"
    $BENCH probe --questions fixtures/corpus-v4/key.v4.json --corpus fixtures/corpus-v4 --json "$OUT/probe-v4-$2.json" >/dev/null 2>"$OUT/probe-v4-$2.err"
    echo "probe-v4-$2 exit=$?"
    $BENCH probe --questions fixtures/corpus-v6-broad/key.v6-broad.json --corpus fixtures/corpus-v6-broad --json "$OUT/probe-v6broad-$2.json" >/dev/null 2>"$OUT/probe-v6broad-$2.err"
    echo "probe-v6broad-$2 exit=$?"
    ;;
  t3-run)
    if [ -n "$1" ]; then export MEM_QA_VERIFIER_MODEL_DIR="$1"; fi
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
    # LoCoMo conversational retrieval — legacy mode
    $BENCH locomo --data fixtures/benchmarks/locomo10.json --conversations 2 --top-k 10 --out "$OUT/locomo-legacy-$label.json" >"$OUT/locomo-legacy-$label.stdout" 2>"$OUT/locomo-legacy-$label.err"
    echo "locomo-legacy-$label exit=$?"
    # LoCoMo conversational retrieval — adaptive mode capped at L4
    $BENCH locomo --data fixtures/benchmarks/locomo10.json --conversations 2 --top-k 10 --search-mode adaptive --max-tier L4 --out "$OUT/locomo-adaptive-$label.json" >"$OUT/locomo-adaptive-$label.stdout" 2>"$OUT/locomo-adaptive-$label.err"
    echo "locomo-adaptive-$label exit=$?"
    # Multi-hop probe: 12 indirect 2-hop + 4 adversarial negative controls
    $BENCH multihop-probe --out "$OUT/multihop-$label.json" >"$OUT/multihop-$label.stdout" 2>"$OUT/multihop-$label.err"
    echo "multihop-$label exit=$?"
    ;;
  t5)
    label="$1"; shift
    for kv in "$@"; do export "$kv"; done
    # frozen gate fixtures: pass must exit 0, fail exit 1, incomplete exit 3
    for f in pass fail incomplete; do
      $BENCH run --questions fixtures/gate/$f.questions.json --report "$OUT/gate-$f-$label.md" >"$OUT/gate-$f-$label.stdout.json" 2>"$OUT/gate-$f-$label.err"
      echo "gate-$f-$label exit=$?"
    done
    # lifecycle suites
    $BENCH lifecycle --corpus fixtures/m2-lifecycle >"$OUT/m2lifecycle-$label.stdout" 2>"$OUT/m2lifecycle-$label.err"
    echo "m2lifecycle-$label exit=$?"
    $BENCH stale --out "$OUT/stale-$label.json" >"$OUT/stale-$label.stdout" 2>"$OUT/stale-$label.err"
    echo "stale-$label exit=$?"
    $BENCH memory-lifecycle --out "$OUT/memorylifecycle-$label.json" >"$OUT/memorylifecycle-$label.stdout" 2>"$OUT/memorylifecycle-$label.err"
    echo "memorylifecycle-$label exit=$?"
    # real-model migration proof (self-skips without candidates)
    cargo test --release -p mem-core --test embedding_migration_live >"$OUT/migration-$label.stdout" 2>&1
    echo "migration-$label exit=$?"
    ;;
  bench)
    label="$1"; shift
    for kv in "$@"; do export "$kv"; done
    $BENCH model-bench --out "$OUT/model-bench-$label.json" >"$OUT/model-bench-$label.stdout.json" 2>"$OUT/model-bench-$label.err"
    echo "model-bench-$label exit=$?"
    ;;
  *)
    echo "unknown phase: $phase" >&2
    exit 2
    ;;
esac
