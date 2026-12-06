# M3 evaluation errata

This file records corrections to the M3-era evaluation record. It adds context
without rewriting the original evidence files.

## v4 insufficiency control `i06` regressed on main

**Recorded:** 2026-12-06
**Tracked as:** https://github.com/andikapradanaarif/ganesh/issues/235

The historical v4 record is `24/24 + 5/6`, adapter agreement `30/30`, and
`150/150` citation resolutions, with only `i05` leaking. `i05` is the
long-documented fixture artifact.

Current `main` at `c2de2656b158126b77776c4cb7a7de4c9e6419c0` instead produces
`24/24 + 4/6` and `156/156` citation resolutions. The additional miss is `i06`:

> On what date did the Curiosity rover's mission end?

The mission has not ended, but the response now returns `ok` with `supported`
confidence and three cited passages. The six additional citation rows are those
three passages opened through both adapters.

A release-build bisect using the certified local embedder, reranker, and QA
verifier produced:

| Commit | v4 result |
|---|---|
| `bacb1c3` | `24/24 + 5/6`, citations `150/150` |
| `c4c73aa` | `24/24 + 5/6`, citations `150/150` |
| `f8409a2` | `24/24 + 5/6`, citations `150/150` |
| `a5a2003` | `24/24 + 4/6`, citations `156/156` |
| `51230a3` | `24/24 + 4/6`, citations `156/156` |
| `a35beed` | `24/24 + 4/6`, citations `156/156` |

First bad commit:

`a5a2003fd2bf20f85c203671c100a740191fe97c` — `M3 Phase 2 PR 2A: incremental
indexing, O(N^2) eligibility fix, dense + query caches, cascade reranker,
scale bench (#228)`

That commit is broad; this bisect identifies the introducing commit, not yet
the exact internal mechanism. No frozen fixture or evidence file was edited.
The correct resolution is a code fix plus a fresh verification record, not a
fixture edit or silent baseline update.

Process correction: retrieval/acceptance PRs must include v4 in addition to
v6-core in the frozen matrix, because v6-core did not catch this regression.
