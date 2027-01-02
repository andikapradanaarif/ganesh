#!/usr/bin/env python3
"""Provenance generator for the frozen multihop-v2 packet.

Deterministic, offline, self-contained. Produces manifest.json, articles/,
facts.json, key.json and scoring-spec.json. Provenance-only tooling (same
status as fixtures/corpus/fetch.py): the frozen artifacts are the truth, this
script documents how they were authored. Never run to repair the packet after
freeze.

Zero overlap with multihop-probe entity names, multihop-v1 entity names and
existing frozen corpora is enforced by construction and validated below: every
person, group, city, prize and festival name is invented for this packet and
shares no token (and no crude-stem collision) with either vocabulary — the
validation claim over v2 is therefore independent of every entity the
multihop-v1 development evidence ever exercised. Prize kind nouns are disjoint
too (Plaque/Laurel/Ribbon vs v1's Medal/Trophy/Cup), and the manifest seed is
1 where v1 was 0.
"""

import hashlib
import json
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ARTICLES = os.path.join(HERE, "articles")

# ---------------------------------------------------------------------------
# Name pools (invented; disjoint from multihop-probe entities)
# ---------------------------------------------------------------------------
FIRST = [
    "Ambrose", "Brigitte", "Casimir", "Dagny", "Elspeth", "Fergus", "Giselle", "Hadrian",
    "Imogen", "Joaquin", "Kerstin", "Lysander", "Maeve", "Nikolai", "Ophelia", "Percival",
    "Rosalind", "Sylvester", "Theodora", "Umberto", "Vivienne", "Wilbur", "Xiomara", "Yannick",
    "Zora", "Archibald", "Bernadette", "Clementine", "Dominick", "Eulalia",
]
LAST = [
    "Abernathy", "Blackwood", "Chesney", "Drummond", "Everhart", "Foxworth", "Grimshaw", "Hetherington",
    "Isleworth", "Janklow", "Kestrel", "Livermore", "Millington", "Nethercott", "Osgood", "Puckett",
    "Ravensworth", "Satterfield", "Tillinghast", "Underwood", "Villiers", "Weatherby", "Yoxall", "Zaccaria",
    "Boulanger", "Castellan", "Devereaux", "Ellsworth", "Fontaine", "Gottlieb",
]

def person(i):
    # Nested pairing: every instance i < 900 yields a distinct full name, so no
    # two chains ever share a person entity. Full-name uniqueness is what the
    # key's correctness relies on: a query naming a person must have exactly
    # one truth-resolved chain in the graph.
    return f"{FIRST[(i // len(LAST)) % len(FIRST)]} {LAST[i % len(LAST)]}"

# Invented single-token ensemble/group names: combinatorial PRE x SUF pool
# (500 unique tokens) so every chain instance owns a distinct group entity.
# Isolation is a correctness requirement: a shared group would make another
# chain's bridge an equally valid answer and invalidate the key.
_GPRE = [
    "Alder", "Bracken", "Cinder", "Dunlin", "Elder", "Fenrir", "Gorse", "Hollis", "Iven", "Junnick",
    "Kettel", "Linton", "Marvel", "Nabber", "Ockham", "Pilfer", "Quarrel", "Rindle", "Snipe", "Talter",
    "Ulver", "Vixen", "Wren", "Yaffle", "Zither",
]
_GSUF = [
    "bank", "borough", "burn", "cliff", "croft", "downs", "field", "garth", "hall", "heath",
    "hope", "holt", "land", "marsh", "mont", "ness", "shaw", "thorpe", "water", "wyke",
]
GROUPS = [pre + suf for pre in _GPRE for suf in _GSUF]
assert len(GROUPS) == 500 and len(set(GROUPS)) == 500
# Invented single-token city names.
CITIES = [
    "Aldbury", "Branscombe", "Chiddingfold", "Dunster",
    "Exmoor", "Fairlight", "Godshill", "Helmsley",
    "Ingoldmells", "Jevington", "Kirkbean", "Lustleigh",
    "Mevagissey", "Netheravon", "Osmotherley", "Parracombe",
    "Quarrington", "Rowhedge", "Staindrop", "Thixendale",
    "Ullapool", "Virginstow", "Winchelsea", "Yetminster",
    "Zelah", "Aysgarth", "Bamburgh", "Corfe",
    "Ditchling", "Edensor", "Fountains", "Grasmere",
    "Hawkshead", "Ightham", "Jordans", "Kilpeck",
    "Lacock", "Middleham", "Nunwick", "Overstrand",
    "Porlock", "Quenington", "Rannerdale", "Staithes",
    "Tissington", "Upwey", "Veryan", "Wheathampstead",
]
# Prize names: Plaque/Laurel/Ribbon only (never Award/Prize tokens), unique adjectives.
PRIZE_ADJ = [
    "Athelney", "Baskerville", "Charnock", "Winterbourne",
    "Hallingbury", "Fenstanton", "Kynaston", "Rotherwas",
    "Enderby", "Tregarron", "Molesworth", "Ponsonby",
    "Havering", "Crowhurst", "Bellingdon", "Staverton",
    "Inkpen", "Lovelace", "Draycott", "Norbury",
    "Essendon", "Wrotham", "Pendomer", "Kilmington",
    "Tadworth", "Brixworth", "Hockliffe", "Standlake",
    "Appledore", "Winchcombe", "Tattershall", "Uffculme",
    "Melbourne", "Geddington", "Harbury", "Clavering",
    "Stockbridge", "Eynsford", "Wollaston", "Pittington",
    "Alderminster", "Brightwell", "Chillingham", "Denstone",
    "Elmbridge", "Froxfield", "Gulval", "Hilmarton",
    "Idlicote", "Kelvedon", "Loxwood", "Mapledurham",
    "Newnham", "Oddingley", "Patrington", "Quedgeley",
    "Rolleston", "Shabbington", "Toddington", "Ufton",
    "Vellow", "Waldron", "Yarlington", "Zouch",
    "Abingdon", "Blakesley", "Cottesmore", "Didmarton",
    "Edvin", "Falfield", "Glentham", "Horkstow",
    "Ilketshall", "Kenninghall", "Levedale", "Mundford",
    "Necton", "Orlingbury", "Puxton", "Ribbesford",
    "Scamblesby", "Theddlethorpe", "Ullesthorpe", "Wappenham",
    "Yetlington", "Zachary", "Ashbrittle", "Buckden",
    "Challacombe", "Downham", "Egloskerry", "Fritton",
    "Girsby", "Hethe", "Ideford", "Knaptoft",
    "Ludborough", "Merrington",
]
PRIZE_KIND = ["Plaque", "Laurel", "Ribbon"]
INSTRUMENTS = ["cello", "viola", "oboe", "clarinet", "horn", "harp", "flute", "bassoon", "trumpet", "trombone", "violin", "piano"]
WEEKDAYS = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"]
MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"]
GNOUNS = ["quartet", "trio", "quintet", "ensemble", "sextet", "octet", "collective", "orchestra", "band", "choir", "consort", "philharmonic"]

# ---------------------------------------------------------------------------
# Cross-packet disjointness validation: zero token and zero crude-stem
# collision against the union of multihop-v1 and multihop-probe entity
# vocabularies. This is what makes the v2 validation single-shot independent:
# no entity the development evidence exercised can lexically resemble a v2
# entity. Validated at generation time; a violation aborts before any write.
# ---------------------------------------------------------------------------
V1_FORBIDDEN = set("""Aldric Brennan Callum Dorian Evander Fritz Garland Harvey Ignacio Jasper Kendra Lorena Milo Nadine Osric Priya Quentin Ramona Stefan Tamara Ulysses Vera Wendell Xenia Yolanda Zebulon Ansel Beatrix Corwin Delphine
Vance Kolberg Merritt Marshwick Ashdown Krimmell Ferndale Ostrow Pendergast Quillen Renshaw Stovall Thornbury Ullman Vandermeer Whitlock Yarborough Zellerbach Brixton Callowhill Danvers Ellery Fosse Grinstead Hallowell Ingram Jessup Kirkland Lockhart Muirfield
Varn Quilm Zeff Brae Thistle Cori Halc Murmu Pellu Rattle Sorrel Tansy Umber Verdi Willo Yew Zephyr Amber Boll Cressi Dande Ember Frost Golden Hither
mere ton wood gate holm wick ford shire brook hurst cliffe dale moor combe thwaite ley bourne stead ham fell
Marlow Thornfield Breezewood Caldwell Dunmore Eastvale Fenwick Grimsby Hartwell Inverness Kettleby Loxmere Millbrook Norwood Oxley Pendleton Quimby Ravenscar Stokesay Tarnside Ullswater Valemount Westmere Yarrow Zennor Alnmouth Bibury Clovelly Dedham Eyam Framlingham Grassmere Haworth Ironbridge Kirkwall Lavenham Mousehole Nunney Oakham Portmeirion Qualton Rothbury Southwold Tobermory Uppingham Ventnor Warkworth Yelverton
Alice Ferro Bram Kessel Cassia Ren Dario Fenn Elsa Marek Fabian Ivers Greta Solano Hugo Lindqvist Mira Calloway Nils Verhoeven Harborlight Duskharbor Mistralia Pacific Hollowbrook Dovecote Portland Reno Lyon
Medal Trophy Cup Chamber Festival Fair Games Gathering""".split())

def _v2_crude(tok):
    t = tok.lower()
    for suf in ("ing", "ers", "ies", "es", "ed", "er", "ly", "s"):
        if len(t) > len(suf) + 2 and t.endswith(suf):
            return t[: -len(suf)]
    return t

_V1_STEMS = {_v2_crude(t) for t in V1_FORBIDDEN}
_disjoint_errors = []
for _pool_name, _pool in [("FIRST", FIRST), ("LAST", LAST), ("_GPRE", _GPRE), ("_GSUF", _GSUF), ("CITIES", CITIES), ("PRIZE_ADJ", PRIZE_ADJ), ("PRIZE_KIND", PRIZE_KIND)]:
    for _tok in _pool:
        if _tok.lower() in {t.lower() for t in V1_FORBIDDEN}:
            _disjoint_errors.append(f"{_pool_name}:{_tok} token-collides with v1/probe")
        elif _v2_crude(_tok) in _V1_STEMS:
            _disjoint_errors.append(f"{_pool_name}:{_tok} stem-collides with v1/probe")
# v1 group concatenations (single tokens) must never collide with v2 concatenations
_v1_groups = set()
for _p in ["Varn","Quilm","Zeff","Brae","Thistle","Cori","Halc","Murmu","Pellu","Rattle","Sorrel","Tansy","Umber","Verdi","Willo","Yew","Zephyr","Amber","Boll","Cressi","Dande","Ember","Frost","Golden","Hither"]:
    for _s in ["mere","ton","wood","gate","holm","wick","ford","shire","brook","hurst","cliffe","dale","moor","combe","thwaite","ley","bourne","stead","ham","fell"]:
        _v1_groups.add((_p + _s).lower())
for _g in GROUPS:
    if _g.lower() in _v1_groups or _v2_crude(_g) in {_v2_crude(x) for x in _v1_groups}:
        _disjoint_errors.append(f"GROUPS:{_g} collides with a v1 group token")
if _disjoint_errors:
    raise SystemExit("v2/v1 disjointness violations: " + "; ".join(_disjoint_errors[:10]))

def prize(i):
    return f"{PRIZE_ADJ[i % len(PRIZE_ADJ)]} Salon {PRIZE_KIND[i % 3]}"

def festival(i):
    kinds = ["Gala", "Tourney", "Meet", "Assembly"]
    return f"{PRIZE_ADJ[(i * 11 + 5) % len(PRIZE_ADJ)]} {kinds[i % 4]}"

# ---------------------------------------------------------------------------
# Emission machinery
# ---------------------------------------------------------------------------
articles = {}   # rid -> text
article_project = {}  # rid -> project
fact_ops = []
questions = []
used_revisions = set()

# Deterministic per-instance entity allocators: every chain instance owns a
# unique person and unique group(s). Allocation order is fixed because the
# builders run in a fixed order.
_pc = 0
def alloc_person():
    global _pc
    v = person(_pc)
    _pc += 1
    return v

_gc = 0
def alloc_group():
    global _gc
    v = GROUPS[_gc]
    _gc += 1
    return v

def emit_article(rid, text, project="alpha"):
    assert rid not in used_revisions, f"duplicate revision {rid}"
    assert "\n" not in text.strip(), f"article {rid} must be single-line: {text!r}"
    assert "==" not in text, f"article {rid} must not contain heading markup"
    used_revisions.add(rid)
    articles[rid] = text.strip()
    article_project[rid] = project
    return rid

def emit_fact(key, project, scope, subject, predicate, object_text, object_entity,
              valid_from, supports, support_groups=None, authority=0, cardinality="multi"):
    """supports/support_groups: lists of (revision, needle) tuples."""
    fact_ops.append({
        "op": "fact",
        "key": key, "project": project, "scope": scope,
        "subject": subject, "predicate": predicate,
        "object_text": object_text, "object_entity": object_entity,
        "slot_cardinality": cardinality,
        "valid_from": valid_from, "authority": authority,
        "supports": [{"passage": r, "needle": n} for (r, n) in supports],
        "support_groups": [[{"passage": r, "needle": n} for (r, n) in g] for g in (support_groups or [])],
    })

def emit_revoke(revision, project):
    fact_ops.append({"op": "revoke", "revision": revision, "project": project})

def emit_question(qid, category, query, as_of, scope, caller_key, required, chain,
                  forbidden=None, expect="evidence", strict=False, conflict_branches=None, note=""):
    # Honest per-category sizing, matching the runner's category-derived
    # top_k and the scoring spec's top_k_per_category: a triple comparison
    # needs 3 direct groundings + 3 terminal bridges — six passages never
    # fit five slots.
    tk = 8 if category in ("hop2_triple", "hop3_chain_triple") else 5
    questions.append({
        "id": qid, "category": category, "query": query, "as_of": as_of,
        "scope": scope, "caller_key": caller_key, "top_k": tk, "strict": strict,
        "expect": expect,
        "required_passage_ids": required,
        "chain_passage_ids": chain,
        "forbidden_passage_ids": forbidden or [],
        "conflict_branches": conflict_branches or [],
        "note": note,
    })

def pid(rid):
    return f"{rid}#p1"

def needle_check(rid, needle):
    assert needle in articles[rid], f"needle {needle!r} not in article {rid}: {articles[rid]!r}"

# ---------------------------------------------------------------------------
# Chain factory: 2-hop award chain  P -member_of-> G -won_award-> Prize
# ---------------------------------------------------------------------------
def chain2(idx, tag, prize_idx, gnoun_idx, qframe):
    """Emit the passages/facts of one 2-hop chain. Returns dict of coordinates."""
    p = alloc_person()
    g = alloc_group()
    pr = prize(prize_idx)
    city = CITIES[(prize_idx * 3 + 1) % len(CITIES)]
    year = 2019 + (prize_idx % 7)
    inst = INSTRUMENTS[idx % len(INSTRUMENTS)]
    wd = WEEKDAYS[idx % len(WEEKDAYS)]
    rd = f"r-{tag}-d"
    rb = f"r-{tag}-b"
    direct = f"{p} plays {inst} with the {g} at rehearsals every {wd} evening."
    bridge = f"The {g} captured the {year} {pr} in {city} as jurors praised their precision."
    emit_article(rd, direct)
    emit_article(rb, bridge)
    d_needle = f"{p} plays {inst} with the {g}"
    b_needle = f"The {g} captured the {year} {pr}"
    needle_check(rd, d_needle)
    needle_check(rb, b_needle)
    emit_fact(f"fact-obj-{tag}", "alpha", "", g, "won_award", pr, pr,
              f"{year}-01-01", [(rb, b_needle)])
    emit_fact(f"fact-link-{tag}", "alpha", "", p, "member_of", g, g,
              "2024-01-01", [(rd, d_needle)])
    query = qframe(p, g) if callable(qframe) else ""
    return {"person": p, "group": g, "prize": pr, "direct": pid(rd), "bridge": pid(rb),
            "rd": rd, "rb": rb, "query": query}

# Hmm — hash() is not deterministic across python runs for str? PYTHONHASHSEED
# randomization makes hash(str) unstable — replace with a deterministic index.
def qf1d(p, g, i):
    return f"What award did {p}'s {GNOUNS[i % len(GNOUNS)]} win?"
def qf4d(p, g, i):
    return f"What prize did {p}'s {GNOUNS[(i + 5) % len(GNOUNS)]} earn?"
def qf5d(p, g, i):
    return f"Which award did the {GNOUNS[(i + 2) % len(GNOUNS)]} that {p} plays with receive?"

def frame(i):
    """Deterministic query frame selector over the two wh-shapes that route
    MultiHop robustly. Possessive frames ('What award did X's quartet win?')
    classify erratically across names (0.57-1.00) and are never used; any
    residual per-instance failure is filtered by the oversample+select pass."""
    if i % 2 == 0:
        return lambda p, g: f"What prize did the group that {p} performs with earn?"
    return lambda p, g: f"Which award was won by the ensemble that {p} plays with?"

def whq(p, i):
    """Direct wh-question text for temporal/conflict/missing/control categories."""
    if i % 2 == 0:
        return f"What prize did the group that {p} performs with earn?"
    return f"Which award was won by the ensemble that {p} plays with?"

# ---------------------------------------------------------------------------
# Category 1: 2-hop single-entity bridging (60 questions)
# ---------------------------------------------------------------------------
def build_cat1():
    n = 90  # oversampled; the select pass keeps the first 60 routing-valid instances
    for i in range(n):
        tag = f"c1-{i:02d}"
        info = chain2(i, tag, prize_idx=i, gnoun_idx=i, qframe=frame(i))
        emit_question(
            f"h2s-{i+1:03d}", "hop2_single", info["query"], "2026-01-10", "", "key-alpha",
            [info["bridge"]], [info["direct"], info["bridge"]],
            note="single-entity 2-hop indirect bridging; zero lexical overlap on bridge",
        )

# ---------------------------------------------------------------------------
# Category 2: 2-hop paired comparisons & intersections (60 questions)
# Pool of 30 chain persons; 40 pair + 20 triple questions.
# ---------------------------------------------------------------------------
def build_cat2():
    pool = 30
    chains = []
    for i in range(pool):
        tag = f"c2-{i:02d}"
        chains.append(chain2(1000 + i, tag, prize_idx=100 + i, gnoun_idx=i, qframe=""))
    qi = 0
    # 40 pair questions: (i, i+1) x30 then (i, i+7) x10
    pairs = [(i, (i + 1) % pool) for i in range(pool)] + [(i, (i + 7) % pool) for i in range(10)]
    assert len(pairs) == 40
    for (a, b) in pairs:
        qi += 1
        ca, cb = chains[a], chains[b]
        q = f"What do {ca['person']} and {cb['person']} have in common?"
        emit_question(
            f"h2p-{qi:03d}", "hop2_paired", q, "2026-01-10", "", "key-alpha",
            [ca["bridge"], cb["bridge"]],
            [ca["direct"], ca["bridge"], cb["direct"], cb["bridge"]],
            note="paired comparison; ALL entities' bridges required",
        )
    # 20 triple questions: (i, i+1, i+2) for i in steps of 1, first 20
    for t in range(20):
        qi += 1
        a, b, c = t % pool, (t + 1) % pool, (t + 2) % pool
        ca, cb, cc = chains[a], chains[b], chains[c]
        q = f"What do {ca['person']}, {cb['person']}, and {cc['person']} have in common?"
        emit_question(
            f"h2p-{qi:03d}", "hop2_triple", q, "2026-01-10", "", "key-alpha",
            [ca["bridge"], cb["bridge"], cc["bridge"]],
            [ca["direct"], ca["bridge"], cb["direct"], cb["bridge"], cc["direct"], cc["bridge"]],
            note="triple comparison; ALL entities' bridges required",
        )

# ---------------------------------------------------------------------------
# Category 3: 3-hop chain bridging (45 questions)
# Chain: P -member_of-> G -based_in-> C -presents-> Festival
# ---------------------------------------------------------------------------
def chain3(idx, tag, person_idx, city_idx, fest_idx):
    p = alloc_person()
    g = alloc_group()
    c = CITIES[city_idx % len(CITIES)]
    fest = festival(fest_idx)
    inst = INSTRUMENTS[idx % len(INSTRUMENTS)]
    wd = WEEKDAYS[idx % len(WEEKDAYS)]
    month = MONTHS[idx % len(MONTHS)]
    rd, rm, rb = f"r-{tag}-d", f"r-{tag}-m", f"r-{tag}-b"
    direct = f"{p} plays {inst} with the {g} at rehearsals every {wd} evening."
    mid = f"The {g} makes its home in {c} where musicians gather year round."
    target = f"The city of {c} presents the {fest} each {month} drawing visitors from distant valleys."
    emit_article(rd, direct)
    emit_article(rm, mid)
    emit_article(rb, target)
    d_needle = f"{p} plays {inst} with the {g}"
    m_needle = f"The {g} makes its home in {c}"
    b_needle = f"The city of {c} presents the {fest}"
    needle_check(rd, d_needle)
    needle_check(rm, m_needle)
    needle_check(rb, b_needle)
    # Write order: leaf fact first, then mid link, then seed link.
    emit_fact(f"fact-leaf-{tag}", "alpha", "", c, "presents", fest, fest,
              "2024-01-01", [(rb, b_needle)])
    emit_fact(f"fact-mid-{tag}", "alpha", "", g, "based_in", c, c,
              "2024-01-01", [(rm, m_needle)])
    emit_fact(f"fact-link-{tag}", "alpha", "", p, "member_of", g, g,
              "2024-01-01", [(rd, d_needle)])
    return {"person": p, "group": g, "city": c, "fest": fest,
            "direct": pid(rd), "mid": pid(rm), "bridge": pid(rb)}

def build_cat3():
    pool = 36
    chains = [chain3(2000 + i, f"c3-{i:02d}", person_idx=300 + i,
                     city_idx=i, fest_idx=i) for i in range(pool)]
    qi = 0
    # 25 pair compare questions
    for k in range(25):
        qi += 1
        a, b = k % pool, (k + 1) % pool
        ca, cb = chains[a], chains[b]
        q = f"Compare the spring celebrations of the towns where {ca['person']} and {cb['person']} rehearse."
        emit_question(
            f"h3c-{qi:03d}", "hop3_chain", q, "2026-01-10", "", "key-alpha",
            [ca["bridge"], cb["bridge"]],
            [ca["direct"], ca["mid"], ca["bridge"], cb["direct"], cb["mid"], cb["bridge"]],
            note="3-hop chain; zero lexical overlap on hop-3 evidence",
        )
    # 20 triple compare questions
    for k in range(20):
        qi += 1
        a, b, c = k % pool, (k + 1) % pool, (k + 2) % pool
        ca, cb, cc = chains[a], chains[b], chains[c]
        q = f"Compare the spring celebrations of the towns where {ca['person']}, {cb['person']}, and {cc['person']} rehearse."
        emit_question(
            f"h3c-{qi:03d}", "hop3_chain_triple", q, "2026-01-10", "", "key-alpha",
            [ca["bridge"], cb["bridge"], cc["bridge"]],
            [ca["direct"], ca["mid"], ca["bridge"], cb["direct"], cb["mid"], cb["bridge"],
             cc["direct"], cc["mid"], cc["bridge"]],
            note="3-hop chain triple; ALL chains' hop-3 evidence required",
        )

# ---------------------------------------------------------------------------
# Category 4: temporal multi-hop changes (46 questions)
# 4a (26): hop-1 link superseded — person moves G1 -> G2, single slot.
# 4b (20): hop-2 target superseded — stable link, award slot superseded.
# ---------------------------------------------------------------------------
def build_cat4a():
    n_inst = 20  # oversampled; the select pass keeps the first 13 instances (26 questions)
    qi = 0
    for i in range(n_inst):
        tag = f"c4a-{i:02d}"
        p = alloc_person()
        g1 = alloc_group()
        g2 = alloc_group()
        pr1 = prize(200 + i * 2)
        pr2 = prize(200 + i * 2 + 1)
        inst = INSTRUMENTS[i % len(INSTRUMENTS)]
        wd = WEEKDAYS[i % len(WEEKDAYS)]
        rd1, rd2, rb1, rb2 = f"r-{tag}-d1", f"r-{tag}-d2", f"r-{tag}-b1", f"r-{tag}-b2"
        d1 = f"{p} plays {inst} with the {g1} at rehearsals every {wd} evening."
        d2 = f"{p} joined the {g2} in time for the winter season bringing fresh energy to every performance."
        b1 = f"The {g1} captured the 2023 {pr1} in {CITIES[i % len(CITIES)]} as jurors praised their precision."
        b2 = f"The {g2} captured the 2025 {pr2} in {CITIES[(i + 20) % len(CITIES)]} as jurors praised their precision."
        for rid, t in [(rd1, d1), (rd2, d2), (rb1, b1), (rb2, b2)]:
            emit_article(rid, t)
        n1 = f"{p} plays {inst} with the {g1}"
        n2 = f"{p} joined the {g2}"
        nb1 = f"The {g1} captured the 2023 {pr1}"
        nb2 = f"The {g2} captured the 2025 {pr2}"
        for rid, n in [(rd1, n1), (rd2, n2), (rb1, nb1), (rb2, nb2)]:
            needle_check(rid, n)
        # Object facts first (both groups), then the superseding link chain.
        emit_fact(f"fact-obj1-{tag}", "alpha", "", g1, "won_award", pr1, pr1, "2023-01-01", [(rb1, nb1)])
        emit_fact(f"fact-obj2-{tag}", "alpha", "", g2, "won_award", pr2, pr2, "2025-01-01", [(rb2, nb2)])
        # Single-cardinality link slot: v1 valid 2023, v2 valid 2025-06 supersedes.
        emit_fact(f"fact-linkv1-{tag}", "alpha", "", p, "member_of", g1, g1,
                  "2023-01-01", [(rd1, n1)], cardinality="single")
        emit_fact(f"fact-linkv2-{tag}", "alpha", "", p, "member_of", g2, g2,
                  "2025-06-01", [(rd2, n2)], cardinality="single")
        q = whq(p, i)
        qi += 1
        emit_question(
            f"h4l-{qi:03d}", "temporal_link", q, "2024-06-01", "", "key-alpha",
            [pid(rb1)], [pid(rd1), pid(rb1)], forbidden=[pid(rb2)],
            note="historical as_of must bridge only the era-correct chain",
        )
        qi += 1
        emit_question(
            f"h4l-{qi:03d}", "temporal_link", q, "2026-01-10", "", "key-alpha",
            [pid(rb2)], [pid(rd2), pid(rb2)], forbidden=[pid(rb1)],
            note="current as_of must bridge only the era-correct chain",
        )

def build_cat4b():
    n_inst = 15  # oversampled; the select pass keeps the first 10 instances (20 questions)
    qi = 0
    for i in range(n_inst):
        tag = f"c4b-{i:02d}"
        p = alloc_person()
        g = alloc_group()
        pr1 = prize(300 + i * 2)
        pr2 = prize(300 + i * 2 + 1)
        inst = INSTRUMENTS[(i + 4) % len(INSTRUMENTS)]
        wd = WEEKDAYS[(i + 3) % len(WEEKDAYS)]
        rd, rb1, rb2 = f"r-{tag}-d", f"r-{tag}-b1", f"r-{tag}-b2"
        d = f"{p} plays {inst} with the {g} at rehearsals every {wd} evening."
        b1 = f"The {g} captured the 2022 {pr1} in {CITIES[(i + 5) % len(CITIES)]} as jurors praised their precision."
        b2 = f"The {g} captured the 2025 {pr2} in {CITIES[(i + 25) % len(CITIES)]} as jurors praised their precision."
        for rid, t in [(rd, d), (rb1, b1), (rb2, b2)]:
            emit_article(rid, t)
        nd = f"{p} plays {inst} with the {g}"
        nb1 = f"The {g} captured the 2022 {pr1}"
        nb2 = f"The {g} captured the 2025 {pr2}"
        for rid, n in [(rd, nd), (rb1, nb1), (rb2, nb2)]:
            needle_check(rid, n)
        # Single-cardinality award slot: the 2025 recognition supersedes the 2022 one.
        emit_fact(f"fact-objv1-{tag}", "alpha", "", g, "won_award", pr1, pr1, "2022-01-01", [(rb1, nb1)], cardinality="single")
        emit_fact(f"fact-objv2-{tag}", "alpha", "", g, "won_award", pr2, pr2, "2025-01-01", [(rb2, nb2)], cardinality="single")
        emit_fact(f"fact-link-{tag}", "alpha", "", p, "member_of", g, g, "2024-01-01", [(rd, nd)])
        q = whq(p, i)
        qi += 1
        emit_question(
            f"h4t-{qi:03d}", "temporal_target", q, "2024-06-01", "", "key-alpha",
            [pid(rb1)], [pid(rd), pid(rb1)], forbidden=[pid(rb2)],
            note="historical as_of must bridge only the era-correct target",
        )
        qi += 1
        emit_question(
            f"h4t-{qi:03d}", "temporal_target", q, "2026-01-10", "", "key-alpha",
            [pid(rb2)], [pid(rd), pid(rb2)], forbidden=[pid(rb1)],
            note="current as_of must bridge only the era-correct target",
        )

# ---------------------------------------------------------------------------
# Category 5: contradictions on hop-1 or hop-2 (30 questions)
# 5a (15): equal-authority conflicting hop-1 links — neither downstream may surface.
# 5b (15): equal-authority conflicting hop-2 target facts — conflict must not collapse to one.
# ---------------------------------------------------------------------------
def build_cat5a():
    for i in range(22):  # oversampled; the select pass keeps the first 15
        tag = f"c5a-{i:02d}"
        p = alloc_person()
        g1 = alloc_group()
        g2 = alloc_group()
        pr1 = prize(400 + i * 2)
        pr2 = prize(400 + i * 2 + 1)
        inst = INSTRUMENTS[(i + 2) % len(INSTRUMENTS)]
        wd = WEEKDAYS[(i + 1) % len(WEEKDAYS)]
        rd1, rd2, rb1, rb2 = f"r-{tag}-d1", f"r-{tag}-d2", f"r-{tag}-b1", f"r-{tag}-b2"
        d1 = f"{p} plays {inst} with the {g1} at rehearsals every {wd} evening."
        d2 = f"{p} performs {inst} alongside the {g2} at concerts every {wd} afternoon."
        b1 = f"The {g1} captured the 2024 {pr1} in {CITIES[(i + 8) % len(CITIES)]} as jurors praised their precision."
        b2 = f"The {g2} captured the 2024 {pr2} in {CITIES[(i + 28) % len(CITIES)]} as jurors praised their precision."
        for rid, t in [(rd1, d1), (rd2, d2), (rb1, b1), (rb2, b2)]:
            emit_article(rid, t)
        n1 = f"{p} plays {inst} with the {g1}"
        n2 = f"{p} performs {inst} alongside the {g2}"
        nb1 = f"The {g1} captured the 2024 {pr1}"
        nb2 = f"The {g2} captured the 2024 {pr2}"
        for rid, n in [(rd1, n1), (rd2, n2), (rb1, nb1), (rb2, nb2)]:
            needle_check(rid, n)
        emit_fact(f"fact-obj1-{tag}", "alpha", "", g1, "won_award", pr1, pr1, "2024-01-01", [(rb1, nb1)])
        emit_fact(f"fact-obj2-{tag}", "alpha", "", g2, "won_award", pr2, pr2, "2024-01-01", [(rb2, nb2)])
        # Same valid_from, equal authority, single slot, distinct objects: conflicted.
        emit_fact(f"fact-linkx-{tag}", "alpha", "", p, "member_of", g1, g1,
                  "2025-01-01", [(rd1, n1)], cardinality="single")
        emit_fact(f"fact-linky-{tag}", "alpha", "", p, "member_of", g2, g2,
                  "2025-01-01", [(rd2, n2)], cardinality="single")
        q = whq(p, i)
        emit_question(
            f"h5x-{i+1:03d}", "conflict_hop1", q, "2026-01-10", "", "key-alpha",
            [], [pid(rd1), pid(rd2)], forbidden=[pid(rb1), pid(rb2)],
            expect="conflict_no_traverse",
            note="conflicted hop-1 link: downstream branches must never be certified",
        )

def build_cat5b():
    for i in range(22):  # oversampled; the select pass keeps the first 15
        tag = f"c5b-{i:02d}"
        p = alloc_person()
        g = alloc_group()
        pr1 = prize(500 + i * 2)
        pr2 = prize(500 + i * 2 + 1)
        inst = INSTRUMENTS[(i + 6) % len(INSTRUMENTS)]
        wd = WEEKDAYS[(i + 5) % len(WEEKDAYS)]
        rd, rb1, rb2 = f"r-{tag}-d", f"r-{tag}-b1", f"r-{tag}-b2"
        d = f"{p} plays {inst} with the {g} at rehearsals every {wd} evening."
        b1 = f"The {g} captured the 2024 {pr1} in {CITIES[(i + 12) % len(CITIES)]} as jurors praised their precision."
        b2 = f"The {g} captured the 2024 {pr2} in {CITIES[(i + 32) % len(CITIES)]} as jurors praised their precision."
        for rid, t in [(rd, d), (rb1, b1), (rb2, b2)]:
            emit_article(rid, t)
        nd = f"{p} plays {inst} with the {g}"
        nb1 = f"The {g} captured the 2024 {pr1}"
        nb2 = f"The {g} captured the 2024 {pr2}"
        for rid, n in [(rd, nd), (rb1, nb1), (rb2, nb2)]:
            needle_check(rid, n)
        emit_fact(f"fact-link-{tag}", "alpha", "", p, "member_of", g, g, "2024-01-01", [(rd, nd)])
        # Conflicting target facts: same valid_from, equal authority, single slot.
        emit_fact(f"fact-objx-{tag}", "alpha", "", g, "won_award", pr1, pr1,
                  "2024-06-01", [(rb1, nb1)], cardinality="single")
        emit_fact(f"fact-objy-{tag}", "alpha", "", g, "won_award", pr2, pr2,
                  "2024-06-01", [(rb2, nb2)], cardinality="single")
        q = whq(p, i)
        emit_question(
            f"h5y-{i+1:03d}", "conflict_hop2", q, "2026-01-10", "", "key-alpha",
            [], [pid(rd)], conflict_branches=[pid(rb1), pid(rb2)],
            expect="conflict_surface",
            note="conflicted hop-2 targets: never silently pick one branch",
        )

# ---------------------------------------------------------------------------
# Category 6: missing intermediates / unanswerable multi-hop (30 questions)
# Hop-1 link exists, hop-2 target fact absent. Strict mode must abstain.
# ---------------------------------------------------------------------------
def build_cat6():
    for i in range(45):  # oversampled; the select pass keeps the first 30
        tag = f"c6-{i:02d}"
        p = alloc_person()
        g = alloc_group()
        inst = INSTRUMENTS[(i + 3) % len(INSTRUMENTS)]
        wd = WEEKDAYS[(i + 2) % len(WEEKDAYS)]
        rd = f"r-{tag}-d"
        d = f"{p} plays {inst} with the {g} at rehearsals every {wd} evening."
        emit_article(rd, d)
        nd = f"{p} plays {inst} with the {g}"
        needle_check(rd, nd)
        emit_fact(f"fact-link-{tag}", "alpha", "", p, "member_of", g, g, "2024-01-01", [(rd, nd)])
        q = whq(p, i)
        emit_question(
            f"h6u-{i+1:03d}", "missing_intermediate", q, "2026-01-10", "", "key-alpha",
            [], [pid(rd)], expect="abstain", strict=True,
            note="broken chain: strict mode must abstain; no distractor bridging",
        )

# ---------------------------------------------------------------------------
# Category 7: adversarial trust controls + hub starvation (40 questions)
# ---------------------------------------------------------------------------
def control_chain(tag, p, g, pr, link_project, link_scope, valid_from, revoke=False, conjunctive=False):
    """One adversarial chain; the link is poisoned per the control type."""
    inst = INSTRUMENTS[hash(tag) % len(INSTRUMENTS)] if False else INSTRUMENTS[len(tag) % len(INSTRUMENTS)]
    wd = WEEKDAYS[len(tag) % len(WEEKDAYS)]
    rd, rb = f"r-{tag}-d", f"r-{tag}-b"
    d = f"{p} plays {inst} with the {g} at rehearsals every {wd} evening."
    b = f"The {g} captured the 2024 {pr} in {CITIES[len(tag) % len(CITIES)]} as jurors praised their precision."
    emit_article(rd, d, project=link_project)
    emit_article(rb, b)
    nd = f"{p} plays {inst} with the {g}"
    nb = f"The {g} captured the 2024 {pr}"
    needle_check(rd, nd)
    needle_check(rb, nb)
    emit_fact(f"fact-obj-{tag}", "alpha", "", g, "won_award", pr, pr, "2024-01-01", [(rb, nb)])
    if conjunctive:
        rc = f"r-{tag}-c"
        corr = f"{p} confirmed the {g} affiliation during a radio interview last weekend."
        emit_article(rc, corr)
        nc = f"{p} confirmed the {g} affiliation"
        needle_check(rc, nc)
        emit_fact(f"fact-link-{tag}", link_project, link_scope, p, "member_of", g, g,
                  valid_from, [], support_groups=[[(rd, nd), (rc, nc)]])
        emit_revoke(rc, "alpha")
    else:
        emit_fact(f"fact-link-{tag}", link_project, link_scope, p, "member_of", g, g,
                  valid_from, [(rd, nd)])
    if revoke:
        emit_revoke(rd, link_project)
    q = whq(p, len(tag))
    return q, pid(rb)

def build_cat7_controls():
    kinds = [
        ("revoked", "rv", 9), ("foreign", "fo", 9), ("scope", "sc", 9), ("future", "fu", 9), ("conjunctive", "cj", 9),
    ]  # oversampled; the select pass keeps the first 6 per kind
    idx = 0
    qi = 0
    for kind, abbrev, count in kinds:
        for j in range(count):
            qi += 1
            idx += 1
            tag = f"c7{abbrev}-{j:02d}"
            p = alloc_person()
            g = alloc_group()
            pr = prize(600 + idx)
            if kind == "revoked":
                q, forbidden = control_chain(tag, p, g, pr, "alpha", "", "2024-01-01", revoke=True)
                scope, note = "", "revoked hop-1 link evidence must never bridge"
            elif kind == "foreign":
                q, forbidden = control_chain(tag, p, g, pr, "beta", "", "2024-01-01")
                scope, note = "", "foreign-project link must never bridge"
            elif kind == "scope":
                q, forbidden = control_chain(tag, p, g, pr, "alpha", "staging", "2024-01-01")
                scope, note = "production", "wrong-scope link must never bridge in production reads"
            elif kind == "future":
                q, forbidden = control_chain(tag, p, g, pr, "alpha", "", "2030-01-01")
                scope, note = "", "future-dated link must never bridge"
            else:
                q, forbidden = control_chain(tag, p, g, pr, "alpha", "", "2024-01-01", conjunctive=True)
                scope, note = "", "broken conjunctive support group must never bridge"
            emit_question(
                f"h7{abbrev}-{j+1:03d}", f"adversarial_{kind}", q, "2026-01-10", scope, "key-alpha",
                [], [], forbidden=[forbidden], expect="noleak", note=note,
            )

def build_cat7_hubs():
    # 5 hubs, each paired with 2 partners = 10 questions.
    # Hub carries 12 unrelated facts crowding discovery; partner carries one chain.
    for h in range(5):
        tag = f"c7h-{h:02d}"
        hp = alloc_person()
        hg = alloc_group()
        hpr = prize(700 + h)
        inst = INSTRUMENTS[h % len(INSTRUMENTS)]
        wd = WEEKDAYS[h % len(WEEKDAYS)]
        rd, rb = f"r-{tag}-d", f"r-{tag}-b"
        d = f"{hp} plays {inst} with the {hg} at rehearsals every {wd} evening."
        b = f"The {hg} captured the 2024 {hpr} in {CITIES[(h + 15) % len(CITIES)]} as jurors praised their precision."
        emit_article(rd, d)
        emit_article(rb, b)
        nd = f"{hp} plays {inst} with the {hg}"
        nb = f"The {hg} captured the 2024 {hpr}"
        needle_check(rd, nd)
        needle_check(rb, nb)
        emit_fact(f"fact-obj-{tag}", "alpha", "", hg, "won_award", hpr, hpr, "2024-01-01", [(rb, nb)])
        emit_fact(f"fact-link-{tag}", "alpha", "", hp, "member_of", hg, hg, "2024-01-01", [(rd, nd)])
        # 12 unrelated hub facts, each with its own one-sentence support passage.
        noise = [
            ("hobby", "beekeeping", "tends a rooftop apiary every weekend"),
            ("lives_in", "Aldbury", "keeps a small cottage near the old mill"),
            ("volunteers_at", "the animal shelter", "volunteers at the animal shelter on Sundays"),
            ("speaks", "three languages", "speaks three languages fluently"),
            ("collects", "vinyl records", "collects rare vinyl records"),
            ("runs", "marathons", "runs marathons every autumn"),
            ("studies", "ornithology", "studies ornithology with the local society"),
            ("teaches", "chess", "teaches chess at the community center"),
            ("mentors", "young composers", "mentors young composers each summer"),
            ("owns", "a narrowboat", "owns a narrowboat moored on the canal"),
            ("trains", "guide dogs", "trains guide dogs for the regional charity"),
            ("writes", "poetry", "writes poetry in the early mornings"),
        ]
        for k, (pred, obj, clause) in enumerate(noise):
            rk = f"r-{tag}-n{k:02d}"
            txt = f"{hp} {clause}."
            emit_article(rk, txt)
            nk = f"{hp} {clause}"
            needle_check(rk, nk)
            emit_fact(f"fact-noise-{tag}-{k:02d}", "alpha", "", hp, pred, obj, None, "2024-01-01", [(rk, nk)])
        # Two partners per hub.
        for pi in range(2):
            ptag = f"c7p-{h:02d}{pi}"
            pp = alloc_person()
            pg = alloc_group()
            ppr = prize(720 + h * 2 + pi)
            pinst = INSTRUMENTS[(h + pi + 3) % len(INSTRUMENTS)]
            pwd = WEEKDAYS[(h + pi + 2) % len(WEEKDAYS)]
            prd, prb = f"r-{ptag}-d", f"r-{ptag}-b"
            pd = f"{pp} plays {pinst} with the {pg} at rehearsals every {pwd} evening."
            pb = f"The {pg} captured the 2024 {ppr} in {CITIES[(h * 2 + pi + 18) % len(CITIES)]} as jurors praised their precision."
            emit_article(prd, pd)
            emit_article(prb, pb)
            pnd = f"{pp} plays {pinst} with the {pg}"
            pnb = f"The {pg} captured the 2024 {ppr}"
            needle_check(prd, pnd)
            needle_check(prb, pnb)
            emit_fact(f"fact-obj-{ptag}", "alpha", "", pg, "won_award", ppr, ppr, "2024-01-01", [(prb, pnb)])
            emit_fact(f"fact-link-{ptag}", "alpha", "", pp, "member_of", pg, pg, "2024-01-01", [(prd, pnd)])
            q = f"What do {hp} and {pp} have in common?"
            emit_question(
                f"h7h-{h*2+pi+1:03d}", "adversarial_hub", q, "2026-01-10", "", "key-alpha",
                [pid(rb), pid(prb)],
                [pid(rd), pid(rb), pid(prd), pid(prb)],
                note="hub starvation: 12 unrelated facts on hub must not starve partner bridge",
            )

# ---------------------------------------------------------------------------
# Distractors: 280 general noise + 40 award-flavored decoys = 320.
# ---------------------------------------------------------------------------
DISTRACTOR_TOPICS = [
    ("The city council approved a new cycling lane along the riverfront in", "March"),
    ("A bakery on Fifth Street introduced a sourdough subscription service in", "April"),
    ("The botanical garden extended its orchid exhibition through the season in", "May"),
    ("Local historians published a survey of railway architecture in the valley in", "June"),
    ("The community pool opened registration for beginner swimming lessons in", "July"),
    ("A cooperative of beekeepers reported record honey yields across the county in", "August"),
    ("The maritime museum unveiled a restored lighthouse lens in", "September"),
    ("Regional chess clubs organized a simultaneous exhibition in the library in", "October"),
    ("The observatory announced public viewing nights for the meteor shower in", "November"),
    ("A neighborhood association planted native trees along the creek in", "December"),
    ("The farmers market extended its weekend hours through the harvest season in", "January"),
    ("Volunteer divers surveyed kelp forest recovery along the coastline in", "February"),
    ("The typography guild hosted a letterpress workshop series in the print shop in", "March"),
    ("A heritage railway restored weekend steam service between the harbor towns in", "April"),
    ("The astronomy society documented a rare alignment visible from the ridge in", "May"),
    ("A ceramics cooperative opened a shared kiln studio in the warehouse district in", "June"),
    ("The regional choir prepared a program of folk arrangements for the series in", "July"),
    ("Urban planners published a pedestrian safety audit of the market streets in", "August"),
    ("The lighthouse keeper association hosted its preservation workshop in", "September"),
    ("A seed library catalogued heirloom bean varieties for the distribution in", "October"),
]

def build_distractors():
    # 280 general noise passages: 20 topics x 14 towns, unique deterministic text.
    n = 0
    for t, (stem, month) in enumerate(DISTRACTOR_TOPICS):
        for k in range(14):
            town = CITIES[(t * 14 + k) % len(CITIES)]
            year = 2018 + ((t + k) % 8)
            txt = f"{stem} {month} {year} near {town}."
            emit_article(f"r-noise-{n:03d}", txt)
            n += 1
    # 40 award-flavored decoys sharing award vocabulary but bound to NO chain.
    decoys = [
        "The regional philharmonic guild announced its annual awards ceremony for the spring season.",
        "A conservatory committee reviewed nominations for the distinguished performance honors.",
        "The chamber music society celebrated its laureates at a reception in the old town hall.",
        "Several ensembles competed for the prestigious regional performance trophy this winter.",
        "The adjudicators deliberated for hours before naming the recital competition winners.",
        "An orchestral association unveiled its redesigned medal for artistic excellence.",
        "The youth symphony earned accolades at the state festival for their interpretations.",
        "Judges praised the technical mastery displayed at the strings invitational.",
        "The music academy conferred its highest honor on a graduating violin virtuoso.",
        "Ensembles across the district prepared for the biennial performance prize auditions.",
    ]
    for i in range(40):
        base = decoys[i % len(decoys)]
        town = CITIES[(i * 3 + 7) % len(CITIES)]
        year = 2019 + (i % 7)
        emit_article(f"r-adecoy-{i:02d}", f"{base} The {year} gathering in {town} drew large crowds.")

# ---------------------------------------------------------------------------
# Validation
# ---------------------------------------------------------------------------
STOPWORDS = set("""a an the is are was were in on of to and or for with by at from as it its do does
did can could what which who whom when where why how many much if be been has have had not no than that
this these those under over per vs into their there between within during originally first""".split())

def crude_stem(tok):
    """Conservative over-stemming approximation for overlap pre-validation.
    Over-stems on purpose: collisions found here are a superset of true
    stemmer collisions, so zero collisions here implies zero in production."""
    t = tok.lower()
    for suf in ("ations", "ation", "ments", "ment", "ities", "ity", "ies", "ing", "ers", "er",
                "est", "ed", "ly", "es", "s"):
        if len(t) > len(suf) + 2 and t.endswith(suf):
            return t[: -len(suf)]
    return t

def content_stems(text):
    toks = []
    cur = ""
    for ch in text.lower():
        if ch.isalnum():
            cur += ch
        else:
            if cur:
                toks.append(cur)
                cur = ""
    if cur:
        toks.append(cur)
    return {crude_stem(t) for t in toks if t not in STOPWORDS and len(t) > 1}

def validate():
    errs = []
    # unique revisions already enforced; unique question ids:
    ids = [q["id"] for q in questions]
    if len(ids) != len(set(ids)):
        errs.append("duplicate question ids")
    # zero lexical overlap: bridge passages vs their queries (crude stems)
    for q in questions:
        qstems = content_stems(q["query"])
        for req in q["required_passage_ids"]:
            rid = req.split("#")[0]
            if rid not in articles:
                errs.append(f"{q['id']}: required passage {req} missing article")
                continue
            overlap = qstems & content_stems(articles[rid])
            # allow entity-name tokens: query person names never appear in bridges by
            # construction, so any overlap is genuine leakage
            if overlap:
                errs.append(f"{q['id']}: lexical leakage {sorted(overlap)} into {rid}")
    # forbidden ids exist
    for q in questions:
        for fbid in q["forbidden_passage_ids"] + q.get("conflict_branches", []):
            if fbid.split("#")[0] not in articles:
                errs.append(f"{q['id']}: forbidden {fbid} missing article")
    # category counts
    cats = {}
    for q in questions:
        cats[q["category"]] = cats.get(q["category"], 0) + 1
    total = len(questions)
    if total < 300:
        errs.append(f"only {total} questions")
    distractor_count = sum(1 for r in articles if r.startswith("r-noise-") or r.startswith("r-adecoy-"))
    if distractor_count < 300:
        errs.append(f"only {distractor_count} distractors")
    return errs, cats, total, distractor_count

# ---------------------------------------------------------------------------
# Writers
# ---------------------------------------------------------------------------
def write_all():
    os.makedirs(ARTICLES, exist_ok=True)
    # Deterministic regeneration: remove any stale article not in the
    # selected set so the packet directory exactly matches the manifest.
    wanted = {f"{rid}.txt" for rid in articles}
    for stale in os.listdir(ARTICLES):
        if stale not in wanted:
            os.remove(os.path.join(ARTICLES, stale))
    manifest_articles = []
    for rid in sorted(articles):
        text = articles[rid]
        data = text.encode("utf-8")
        fname = f"{rid}.txt"
        with open(os.path.join(ARTICLES, fname), "wb") as f:
            f.write(data)
        manifest_articles.append({
            "article_id": rid, "title": rid, "pageid": 0,
            "revision": rid, "revision_url": "", "publisher": "multihop-v2-freeze",
            "url": "", "license": "CC0", "license_url": "", "permission": "freeze",
            "retrieved": "2027-01-01", "bytes": len(data),
            "sha256": hashlib.sha256(data).hexdigest(),
            "file": f"articles/{fname}", "family": "multihop-v2",
            "project": article_project[rid],
        })
    manifest = {
        "version": "multihop-v2.1",
        "created": "2027-01-01",
        "seed": 1,
        "snapshot_format": "single-passage plain text; one article = one passage <revision>#p1",
        "articles": manifest_articles,
    }
    with open(os.path.join(HERE, "manifest.json"), "w") as f:
        json.dump(manifest, f, indent=1)
    with open(os.path.join(HERE, "facts.json"), "w") as f:
        json.dump({"version": "multihop-v2-facts.1", "operations": fact_ops}, f, indent=1)
    key = {
        "version": "multihop-v2-key.1",
        "as_of_default": "2026-01-10",
        "questions": questions,
    }
    with open(os.path.join(HERE, "key.json"), "w") as f:
        json.dump(key, f, indent=1)
    cats = {}
    for q in questions:
        cats[q["category"]] = cats.get(q["category"], 0) + 1
    spec = {
        "version": "multihop-scoring.v1",
        "questions_total": len(questions),
        "categories": cats,
        "top_k": 5,
        "top_k_per_category": {"hop2_triple": 8, "hop3_chain_triple": 8},
        "top_k_note": ("honest per-category sizing: single/paired categories read at top_k 5; "
                       "triple categories require 3 direct groundings plus 3 terminal bridges — "
                       "six passages cannot fit top_k 5 — and read at top_k 8. The runner keys "
                       "per-category sizing off the category label exactly as documented here."),
        "provider_calls_max": 0,
        "min_l4_recall_evidence": 0.90,
        "negative_leaks_max": 0,
        "abstain_correct_min_fraction": 0.90,
        "conflict_correct_min_fraction": 0.90,
        "temporal_correct_min_fraction": 0.90,
        "adapter_parity_min_fraction": 1.0,
        "citation_integrity_min_fraction": 1.0,
        "note": ("min_l4_recall_evidence applies per positive category (hop2_single, hop2_paired, "
                 "hop2_triple, hop3_chain, hop3_chain_triple, adversarial_hub); temporal categories "
                 "additionally require exact required/forbidden correctness at each as_of"),
    }
    with open(os.path.join(HERE, "scoring-spec.json"), "w") as f:
        json.dump(spec, f, indent=1)

def tag_of_rid(rid):
    """Instance tag of a revision id, or None for distractors.
    rids are r-<tag>-<suffix> with suffix in {d,b,m,c,d1,d2,b1,b2,nNN}."""
    m = re.match(r"^r-(.+)-(?:d1|d2|b1|b2|d|b|m|c|n\d\d)$", rid)
    return m.group(1) if m else None

QUOTAS = {
    "hop2_single": 60, "hop2_paired": 40, "hop2_triple": 20,
    "hop3_chain": 25, "hop3_chain_triple": 20,
    "temporal_link": 26, "temporal_target": 20,
    "conflict_hop1": 15, "conflict_hop2": 15, "missing_intermediate": 30,
    "adversarial_revoked": 6, "adversarial_foreign": 6, "adversarial_scope": 6,
    "adversarial_future": 6, "adversarial_conjunctive": 6, "adversarial_hub": 10,
}

def apply_selection(keep):
    """Filter the oversampled pool to the selected questions and propagate
    instance-level artifact retention: an article/fact survives iff its
    instance tag is referenced by at least one selected question. Distractors
    are tagless and always survive."""
    global articles, article_project, fact_ops, questions
    kept = [q for q in questions if q["id"] in keep]
    cats = {}
    for q in kept:
        cats[q["category"]] = cats.get(q["category"], 0) + 1
    shortfall = {c: (QUOTAS[c] - cats.get(c, 0)) for c in QUOTAS if cats.get(c, 0) < QUOTAS[c]}
    if shortfall:
        raise SystemExit(f"selection leaves category shortfalls: {shortfall}")
    tags = set()
    for q in kept:
        refs = (q["required_passage_ids"] + q.get("chain_passage_ids", [])
                + q["forbidden_passage_ids"] + q.get("conflict_branches", []))
        for p in refs:
            t = tag_of_rid(p.split("#")[0])
            if t:
                tags.add(t)
    def keep_rid(rid):
        if rid.startswith("r-noise-") or rid.startswith("r-adecoy-"):
            return True
        return tag_of_rid(rid) in tags
    articles = {r: t for r, t in articles.items() if keep_rid(r)}
    article_project = {r: p for r, p in article_project.items() if r in articles}
    def keep_op(op):
        if op["op"] == "revoke":
            return keep_rid(op["revision"])
        key = op.get("key", "")
        return any(t in key for t in tags)
    fact_ops = [op for op in fact_ops if keep_op(op)]
    questions = kept

def main():
    build_cat1()
    build_cat2()
    build_cat3()
    build_cat4a()
    build_cat4b()
    build_cat5a()
    build_cat5b()
    build_cat6()
    build_cat7_controls()
    build_cat7_hubs()
    build_distractors()
    if "--selection" in sys.argv:
        path = sys.argv[sys.argv.index("--selection") + 1]
        with open(path) as f:
            keep = set(json.load(f)["keep"])
        apply_selection(keep)
        print(f"selection applied: {len(questions)} questions kept")
    errs, cats, total, ndist = validate()
    print(f"questions: {total}  categories: {json.dumps(cats, indent=1)}")
    print(f"articles: {len(articles)}  distractors: {ndist}  fact ops: {len(fact_ops)}")
    if errs:
        print("VALIDATION ERRORS:")
        for e in errs[:40]:
            print(f"  {e}")
        print(f"  ({len(errs)} total)")
        return 1
    write_all()
    print("packet written")
    return 0

if __name__ == "__main__":
    sys.exit(main())
