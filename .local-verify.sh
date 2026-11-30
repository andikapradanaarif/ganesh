#!/bin/bash
cd /Users/andikaarif/Documents/p/playground/ganesh/.local/wt/m2block
export GANESH_REQUIRE_EMBEDDER=1 GANESH_REQUIRE_RERANKER=1 GANESH_REQUIRE_QA_VERIFIER=1
B=./target/release/ganesh-bench
mkdir -p /tmp/m2block-reports
run_gate() {
  local n=$1 q=$2 corp=$3 spec=$4
  $B run --questions "$q" --report /tmp/m2block-reports/$n.md --corpus "$corp" --mode gate --scoring-spec "$spec" >/tmp/m2block-reports/$n.log 2>&1
  echo "$n exit $?"
  grep -iE "scenarios correct|adapter scenarios|citation" /tmp/m2block-reports/$n.md 2>/dev/null | head -3
}
echo "== gates =="
run_gate v2 fixtures/questions-v2/heldout.v2.json fixtures/corpus-v2 fixtures/questions-v2/scoring-spec.json
run_gate v4 fixtures/corpus-v4/key.v4.json fixtures/corpus-v4 fixtures/corpus-v4/scoring-spec.json
run_gate v6c fixtures/corpus-v6-core/key.v6-core.json fixtures/corpus-v6-core fixtures/corpus-v6-core/scoring-spec.json
run_gate v6b fixtures/corpus-v6-broad/key.v6-broad.json fixtures/corpus-v6-broad fixtures/corpus-v6-broad/scoring-spec.json
echo "== xfer =="
run_gate xfer1 fixtures/m2-xfer-v1/key.m2-xfer-v1.json fixtures/m2-xfer-v1 fixtures/m2-xfer-v1/scoring-spec.json
run_gate xfer2 fixtures/m2-xfer-v2/key.m2-xfer-v2.json fixtures/m2-xfer-v2 fixtures/m2-xfer-v2/scoring-spec.json
echo "== lifecycle family =="
$B lifecycle >/tmp/m2block-reports/lifecycle.log 2>&1; echo "lifecycle exit $?"; tail -2 /tmp/m2block-reports/lifecycle.log
$B web-acceptance --corpus fixtures/m2-lifecycle >/tmp/m2block-reports/webaccept.log 2>&1; echo "webaccept exit $?"; tail -2 /tmp/m2block-reports/webaccept.log
$B lifecheck --corpus fixtures/m2-xfer-v1 --scenario fixtures/m2-xfer-v1/scenario.lifecycle.json >/tmp/m2block-reports/lc1.log 2>&1; echo "lifecheck1 exit $?"; tail -2 /tmp/m2block-reports/lc1.log
$B lifecheck --corpus fixtures/m2-xfer-v2 --scenario fixtures/m2-xfer-v2/scenario.lifecycle.json >/tmp/m2block-reports/lc2.log 2>&1; echo "lifecheck2 exit $?"; tail -2 /tmp/m2block-reports/lc2.log
echo "== DONE =="
