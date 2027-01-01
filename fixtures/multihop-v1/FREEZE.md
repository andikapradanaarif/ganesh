# multihop-v1 — frozen multi-hop retrieval packet

Stage 1 / PR 1D held-out packet. **Frozen: never edit any file in this
directory after the freeze commit.** Regeneration is provenance-only;
`generate.py` is deterministic (no randomness, no timestamps) and exists so
the construction can be audited — not so outcomes can be tuned by tweaking
the generator. Any change means a new `multihop-v2` directory.

## Contents

| File | Role |
| --- | --- |
| `manifest.json` | 981 articles (single-line synthetic passages): 661 chain/control passages + 320 distractors, with sha256, bytes, project |
| `articles/*.txt` | article bodies, one single-line passage each |
| `facts.json` | 667 fact operations replayed verbatim through the REST write API by the runner (fact writes in idempotency order, then revocations) |
| `key.json` | 311 questions: query, category, as_of, scope, caller_key, strict, expect, required/forbidden passage ids, chain ids, conflict branches |
| `scoring-spec.json` | acceptance denominators and thresholds enforced by `mem-bench multihop-eval` |

## Categories (per scoring-spec)

1. `hop2_single` (60) — 2-hop indirect single-entity bridging, zero stemmed
   lexical overlap between query and bridge passage.
2. `hop2_paired` (40) / `hop2_triple` (20) — paired/triple comparisons
   requiring ALL target entities' bridges (entity-balanced completeness).
3. `hop3_chain` (25) / `hop3_chain_triple` (20) — 3-hop chains through two
   truth-verified intermediate links.
4. `temporal_link` (26) / `temporal_target` (20) — superseded hop-1 links or
   hop-2 targets; queries pin historical vs current as_of; superseded/future
   passages are forbidden at the wrong as_of.
5. `conflict_hop1` (15) / `conflict_hop2` (15) — equal-authority conflicts on
   the intermediate link or target; the engine must surface conflict / fail
   closed, never silently traverse one contradictory branch.
6. `missing_intermediate` (30) — broken chains plus keyword-sharing
   distractors; strict reads must abstain without bridging distractors.
7. Adversarial trust controls: `adversarial_revoked` (6), `adversarial_foreign`
   (6, foreign project ACL), `adversarial_scope` (6, wrong scope),
   `adversarial_future` (6, valid_from > as_of), `adversarial_conjunctive`
   (6, incomplete conjunctive support group), plus `adversarial_hub` (10,
   positive hub-starvation control: one 12+-fact hub entity alongside a
   low-degree second seed whose bridge must still surface).

Distractor density: 320 decoy/noise passages (320/981 of the corpus) sharing
surface vocabulary with chain passages but no truth-resolved links.

## Validation invariants enforced before freezing

- unique question ids, unique revision ids, single-line single-passage articles
- every support needle resolvable to an exact substring of its passage
- zero stemmed lexical overlap (production stemmer) between each indirect
  question's content tokens and every required bridge passage
- every question routes `MultiHop` under the certified embedder (structural
  compare frames are name-invariant; wh-frame instances validated individually)
- negative controls: revoked/foreign/wrong-scope/future/broken-conjunctive
  passages appear ONLY as `forbidden_passage_ids`, never as required evidence
- zero entity-name overlap with the `multihop-probe` dev scenarios or any
  existing frozen corpus (disjoint synthetic namespace `r-h*`/`r-c*`/`r-noise-*`)

## Construction provenance (audit only)

`generate.py` emits an oversampled candidate pool (~1.5x per wh-frame
category) with strict entity isolation: every chain instance owns a unique
person (900-combo nested pairing) and a unique invented group token (500-token
combinatorial pool), so no two chains share an entity and every key answer is
unambiguous. Wh-questions use only the two shapes empirically robust across
names ("What prize did the group that X performs with earn?" / "Which award
was won by the ensemble that X plays with?"); possessive wh-frames classify
erratically and are never used. Because semantic MultiHop routing is
name-dependent, construction used a deterministic two-pass selection fixed
a priori: route every candidate under the certified embedder, keep the first
N passing instances per category in id order (`selection.json`), regenerate.
Selection uses only an intrinsic property of the question text (its routing),
never any retrieval outcome. Final validation confirmed all 311 questions
classify MultiHop. `selection.json` is committed as provenance; it is not
needed to run the packet.

## Runner

```bash
cargo run --release -p mem-bench -- multihop-eval \
  --packet fixtures/multihop-v1 --config compact --out report.json
cargo run --release -p mem-bench -- multihop-eval \
  --packet fixtures/multihop-v1 --validate-only
```

Both `compact` (MEM_RERANK_POOL=8) and `default` (MEM_RERANK_POOL=32) configs
are part of the evaluation; the freeze predates all tuning.
