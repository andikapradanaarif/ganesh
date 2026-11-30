#!/bin/bash
cd /Users/andikaarif/Documents/p/playground/ganesh/.local/wt/m2block
export GANESH_REQUIRE_EMBEDDER=1 GANESH_REQUIRE_RERANKER=1 GANESH_REQUIRE_QA_VERIFIER=1
B=./target/release/ganesh-bench
echo "== gate exits =="
$B run --questions fixtures/questions-v2/heldout.v2.json --corpus fixtures/corpus-v2 --mode gate --scoring-spec fixtures/questions-v2/scoring-spec.json >/tmp/v2.log 2>&1; echo "v2 exit $?"
tail -1 /tmp/v2.log
for c in "v4 fixtures/corpus-v4 fixtures/corpus-v4/key.v4.json" "v6c fixtures/corpus-v6-core fixtures/corpus-v6-core/key.v6core.json" "v6b fixtures/corpus-v6-broad fixtures/corpus-v6-broad/key.v6broad.json" "xfer1 fixtures/m2-xfer-v1 fixtures/m2-xfer-v1/key.xfer.json" "xfer2 fixtures/m2-xfer-v2 fixtures/m2-xfer-v2/key.xfer.json"; do
  set -- $c; n=$1; corp=$2; key=$3
  if [ -f "$key" ]; then
    $B run --corpus $corp --key $key >/tmp/$n.log 2>&1; echo "$n exit $?"; grep -iE "scenarios|correct|citations" /tmp/$n.log | tail -3
  else echo "$n key missing $key"; fi
done
echo "== lifecycle/webaccept/lifecheck =="
$B lifecycle 2>&1 | grep -iE "passed|failed|PASS|FAIL" | tail -1
$B web-acceptance --corpus fixtures/m2-lifecycle 2>&1 | grep -iE "passed|failed|PASS|FAIL" | tail -1
$B lifecheck --corpus fixtures/m2-xfer-v1 --scenario fixtures/m2-xfer-v1/scenario.lifecycle.json 2>&1 | grep -iE "passed|failed" | tail -1
$B lifecheck --corpus fixtures/m2-xfer-v2 --scenario fixtures/m2-xfer-v2/scenario.lifecycle.json 2>&1 | grep -iE "passed|failed" | tail -1
echo "== done =="
