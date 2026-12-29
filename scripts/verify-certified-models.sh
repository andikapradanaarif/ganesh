#!/usr/bin/env bash
# Certified-model verification gate shared byte-for-byte between local
# development and CI (.github/workflows/certified-models.yml). Any change to
# the gates MUST go through this script so local and CI can never drift.
set -euo pipefail

cd "$(dirname "$0")/.."

OUT_DIR="${CERTIFIED_REPORT_DIR:-$(mktemp -d /tmp/certified-models.XXXXXX)}"
mkdir -p "$OUT_DIR"
echo "certified-model gate: reports -> $OUT_DIR"

echo "==> cargo build --release --workspace"
cargo build --release --workspace

echo "==> verify-models checksum gate"
# --require-all-roles: a partial manifest silently certifies a degraded
# pipeline. The receipt is tee'd into the report directory so the workflow
# publishes it alongside the probe evidence.
target/release/mem-bench verify-models --manifest .github/certified-models.json --require-all-roles | tee "$OUT_DIR/verify-models.json"

export MEM_REQUIRE_EMBEDDER=1
export MEM_REQUIRE_RERANKER=1
export MEM_REQUIRE_QA_VERIFIER=1

echo "==> model-required test suite"
cargo test --release -p mem-core --lib
cargo test --release -p mem-core --test embedding_migration --test facts_embedding_merge --test incremental_parity --test model_portability --test round6_regression --test status_zero_drift --test funnel_observability --test rerank_parallel_profiling --test model_identity_getters --test empty_recall_funnel --test embedder_unavailable_profiling --test adaptive_bridge_admission --test dense_execution_funnel --test adaptive_clamp_mock
cargo test --release -p mem-server --test adaptive_search_http
cargo test --release -p mem-server --test security_http -- startup_
cargo test --release -p mem-bench

echo "==> frozen executable gates"
set +e
target/release/mem-bench run --questions fixtures/gate/pass.questions.json --report "$OUT_DIR/gate-pass.md" >/dev/null 2>&1
pass_code=$?
target/release/mem-bench run --questions fixtures/gate/fail.questions.json --report "$OUT_DIR/gate-fail.md" >/dev/null 2>&1
fail_code=$?
target/release/mem-bench run --questions fixtures/gate/incomplete.questions.json --report "$OUT_DIR/gate-incomplete.md" >/dev/null 2>&1
incomplete_code=$?
set -e
echo "gate pass exit=$pass_code (want 0), fail exit=$fail_code (want 1), incomplete exit=$incomplete_code (want 3)"
[ "$pass_code" -eq 0 ] || { echo "FATAL: pass fixture did not PASS"; exit 1; }
[ "$fail_code" -eq 1 ] || { echo "FATAL: fail fixture did not FAIL"; exit 1; }
[ "$incomplete_code" -eq 3 ] || { echo "FATAL: incomplete fixture did not INCOMPLETE"; exit 1; }

echo "==> corpus-v6-core frozen gate"
target/release/mem-bench run --questions fixtures/corpus-v6-core/key.v6-core.json --corpus fixtures/corpus-v6-core --report "$OUT_DIR/v6-core.md" | tail -5

echo "==> m2-lifecycle frozen gate"
target/release/mem-bench lifecycle --corpus fixtures/m2-lifecycle | tail -3

echo "==> model-probe"
target/release/mem-bench model-probe > "$OUT_DIR/model-probe.json"
# Full-availability certification: a silently degraded model (missing
# reranker/QA weights, zero RSS capture) is as much a gate failure as a bad
# checksum — the certified gate exists to prove the pipeline genuinely ran.
python3 -c "
import json, sys
d = json.load(open('$OUT_DIR/model-probe.json'))
manifest = json.load(open('.github/certified-models.json'))
ok = d.get('status') == 'ok'
rr = d.get('reranker', {}).get('available') is True
qa = d.get('qa_verifier', {}).get('available') is True
rss = (d.get('process', {}).get('peak_rss_kib') or 0) > 0
# Runtime identity pinning: the probe's measured bundle hash must match the
# manifest pin EXACTLY for every role — any uncertified mem_model.json or
# inference-affecting env override (MEM_RERANK_PASSAGE_TOKENS,
# MEM_QA_UNANSWERABLE_THRESHOLD, MEM_EMBED_QUERY_PREFIX, ...) changes the
# effective configuration and therefore the runtime hash, failing loudly.
hash_failures = []
for role, probe_key in [('embedder', 'embedder'), ('reranker', 'reranker'), ('qa_verifier', 'qa_verifier')]:
    pin = manifest.get('models', {}).get(role, {}).get('expected_runtime_hash')
    actual = d.get(probe_key, {}).get('bundle_hash')
    if not pin or not str(pin).strip():
        hash_failures.append('%s: certified manifest is missing a non-empty expected_runtime_hash pin' % role)
    elif actual != pin:
        hash_failures.append('%s: runtime hash %r != certified pin %r' % (role, actual, pin))
for f in hash_failures:
    print('model-probe: HASH MISMATCH', f)
st = d.get('status')
rssv = d.get('process', {}).get('peak_rss_kib')
print('model-probe: status=%r reranker_available=%s qa_available=%s peak_rss=%s' % (st, rr, qa, rssv))
sys.exit(0 if (ok and rr and qa and rss and not hash_failures) else 1)
" || {
  echo "FATAL: model-probe certification incomplete — need status ok + reranker + qa_verifier + positive peak RSS + runtime hashes matching the certified pins"
  exit 1
}

echo "==> probe --json funnel report"
target/release/mem-bench probe --questions fixtures/gate/pass.questions.json --json "$OUT_DIR/probe-funnel.json" >/dev/null
[ -s "$OUT_DIR/probe-funnel.json" ] || { echo "FATAL: probe-funnel.json missing"; exit 1; }
grep -q 'probe-funnel.v1' "$OUT_DIR/probe-funnel.json" || { echo "FATAL: probe-funnel.json missing version marker"; exit 1; }

echo "certified-model gate: ALL GATES PASSED (reports in $OUT_DIR)"
