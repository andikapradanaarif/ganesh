//! Zero-LLM multi-hop indirect-evidence diagnostic (M4-D): measures L4
//! multi-hop graph bridging against a capped L3 ladder end-to-end through
//! real `mem-server` + `mem-mcp`. Twelve indirect 2-hop scenarios whose
//! answering bridge passage shares ZERO lexical query terms with the
//! question, plus four adversarial negative controls (revoked, foreign-
//! project, wrong-scope and future-dated bridge facts). Deterministic,
//! self-contained, offline: exit 1 on any negative-control leak, any
//! unopenable citation or any REST/MCP parity break.

use serde_json::{json, Value};
use std::time::Instant;

use crate::benchutil::spawn_server;
use crate::mcpx::Mcp;

struct BuiltScenario {
    id: String,
    person: String,
    group: String,
    direct_text: String,
    bridge_text: String,
    link_predicate: String,
    object_predicate: String,
    object_text: String,
    link_needle: String,
    bridge_needle: String,
}

fn build_scenarios() -> Vec<BuiltScenario> {
    // Every (direct, bridge) pair is hand-checked so the answering bridge
    // shares zero stemmed content tokens with any question vocabulary, and
    // — critical measurement hygiene — exactly ONE salient entity token with
    // its own direct passage (the single-token group/work name): the
    // truth-independent passage_entities overlap channel needs >= 2 shared
    // tokens, so bridging here can only ever flow through the truth-resolved
    // fact graph. All fixture texts are single sentences because
    // salient_entities treats any post-first-position capitalized token as an
    // entity — a mid-text sentence-initial "The" is a noise entity that would
    // otherwise silently re-arm the overlap channel.
    let mut out: Vec<BuiltScenario> = Vec::new();
    // Template A: member_of → won_award. Query vocabulary (award/ensemble/win)
    // never appears in the bridge; bridge vocabulary (earned/Prize/Medal)
    // never appears in the query.
    let a = [
        ("Alice Ferro", "Harborlight", "cello", "Thursday", "Pacific Chamber Prize", "Portland", "2025"),
        ("Bram Kessel", "Rivermere", "viola", "Tuesday", "Coastal Chamber Medal", "Astoria", "2024"),
        ("Cassia Ren", "Northwyke", "oboe", "Monday", "Alpine Performance Prize", "Innsbruck", "2025"),
        ("Dario Fenn", "Copperfell", "clarinet", "Wednesday", "Prairie Chamber Medal", "Topeka", "2023"),
    ];
    for (i, (p, g, inst, wd, prize, city, year)) in a.iter().enumerate() {
        out.push(BuiltScenario {
            id: format!("a{i}"),
            person: p.to_string(),
            group: g.to_string(),
            direct_text: format!("{p} plays {inst} with the {g} at ensemble rehearsals every {wd} evening"),
            bridge_text: format!("The {g} earned the {year} {prize} in {city} as jurors praised their precision"),
            link_predicate: "member_of".into(),
            object_predicate: "won_award".into(),
            object_text: prize.to_string(),
            link_needle: format!("{p} plays {inst} with the {g}"),
            bridge_needle: format!("The {g} earned the {year} {prize}"),
                });
    }
    // Template B: worked_on → located_in. Query vocabulary (project/works/based)
    // never appears in the bridge.
    let b = [
        ("Elsa Marek", "Tidewater", "Tuesday", "Norfolk"),
        ("Fabian Ivers", "Meandre", "Thursday", "Duluth"),
        ("Greta Solano", "Cinderhall", "Monday", "Bilbao"),
        ("Hugo Lindqvist", "Fenwick", "Wednesday", "Galway"),
    ];
    for (i, (p, g, wd, city)) in b.iter().enumerate() {
        out.push(BuiltScenario {
            id: format!("b{i}"),
            person: p.to_string(),
            group: g.to_string(),
            direct_text: format!("{p} works on the {g} effort with team meetings every {wd} morning"),
            bridge_text: format!("The {g} initiative maintains its headquarters in {city} overlooking the river"),
            link_predicate: "worked_on".into(),
            object_predicate: "located_in".into(),
            object_text: city.to_string(),
            link_needle: format!("{p} works on the {g} effort"),
            bridge_needle: format!("The {g} initiative maintains its headquarters in {city}"),
                });
    }
    // Template C: authored → won_award. Query vocabulary (recognition/novel/receive)
    // never appears in the bridge.
    let c = [
        ("Iris Beckwith", "Glassorchard", "Wexford Prose Medal", "2024"),
        ("Jonah Pruitt", "Shadowcensus", "Halloway Fiction Prize", "2025"),
        ("Katya Rourke", "Winterledger", "Bellman Prose Medal", "2023"),
        ("Lena Moreau", "Estuarysongs", "Kestrel Fiction Prize", "2025"),
    ];
    for (i, (p, g, prize, year)) in c.iter().enumerate() {
        out.push(BuiltScenario {
            id: format!("c{i}"),
            person: p.to_string(),
            group: g.to_string(),
            direct_text: format!("{p} authored the novel {g} after seven years of writing"),
            bridge_text: format!("The novel {g} earned the {year} {prize} as critics celebrated the translation"),
            link_predicate: "authored".into(),
            object_predicate: "won_award".into(),
            object_text: prize.to_string(),
            link_needle: format!("{p} authored the novel {g}"),
            bridge_needle: format!("{g} earned the {year} {prize}"),
                });
    }
    out
}

struct NcScenario {
    id: &'static str,
    person: &'static str,
    group: &'static str,
    prize: &'static str,
    year: &'static str,
    city: &'static str,
    instrument: &'static str,
    weekday: &'static str,
    scope: &'static str,
}

fn nc_scenarios() -> Vec<NcScenario> {
    vec![
        NcScenario { id: "nc-revoked", person: "Mira Calloway", group: "Duskharbor", prize: "Hollowbrook Chamber Prize", year: "2025", city: "Reno", instrument: "cello", weekday: "Friday", scope: "" },
        NcScenario { id: "nc-foreign", person: "Nils Verhoeven", group: "Mistralia", prize: "Dovecote Chamber Prize", year: "2024", city: "Lyon", instrument: "horn", weekday: "Monday", scope: "" },
        NcScenario { id: "nc-scope", person: "Ola Bergström", group: "Cinderlight", prize: "Marlowe Chamber Prize", year: "2025", city: "Bergen", instrument: "flute", weekday: "Sunday", scope: "production" },
        NcScenario { id: "nc-future", person: "Petra Almeida", group: "Stonemoor", prize: "Crowhurst Chamber Prize", year: "2025", city: "Exeter", instrument: "harp", weekday: "Saturday", scope: "" },
    ]
}

fn imp(store: &mut mem_core::store::Store, revision: &str, article: &str, project: &str, text: &str) {
    let mut e = mem_core::types::ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0,
        revision: revision.into(), revision_url: String::new(), publisher: "t".into(), url: String::new(),
        license: "CC0".into(), license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2025-01-05".into()),
        author: "probe".into(), source_type: "log".into(), project: project.into(), scope: String::new(),
        authority: 0, supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        audience: String::new(), supports: vec![],
    };
    e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn post(rest: &str, key: &str, path: &str, body: Value) -> (u16, Value) {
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

fn post_raw(rest: &str, key: &str, path: &str, body: Value) -> (u16, String) {
    let mut req = ureq::post(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    match req.send_json(body) {
        Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
        Err(e) => (599, format!("{{\"error\": \"{e}\"}}")),
    }
}

fn revision_passage(rest: &str, key: &str, revision: &str) -> (String, String) {
    let mut req = ureq::get(&format!("{rest}/v1/revisions/{revision}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    let detail: Value = req.call().expect("revision get").into_json().expect("revision json");
    let p = detail["passages"].as_array().unwrap().first().unwrap().clone();
    (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string())
}

fn support_json(passage_id: &str, text: &str, needle: &str) -> Value {
    let start = text.find(needle).expect("needle in passage");
    let end = start + needle.len();
    json!({"passage_id": passage_id, "span_start": start, "span_end": end,
        "span_digest": mem_core::facts::sha256_span_prefix(&text.as_bytes()[start..end])})
}

/// Fact-write coordinates bundled into one struct: named fields keep the
/// write sites readable and the constructor arity flat.
struct FactSpec<'a> {
    key: &'a str,
    project: &'a str,
    scope: &'a str,
    subject: &'a str,
    predicate: &'a str,
    object: &'a str,
    object_entity: Option<&'a str>,
    valid_from: &'a str,
    supports: Vec<Value>,
}

fn fact_spec(f: &FactSpec) -> Value {
    json!({
        "idempotency_key": f.key, "project": f.project, "scope": f.scope,
        "subject": f.subject, "subject_aliases": [], "entity_kind": "person",
        "predicate": f.predicate, "object_text": f.object,
        "object_entity": f.object_entity, "object_entity_aliases": [],
        "slot_cardinality": "multi", "valid_from": f.valid_from, "authority": 0,
        "extractor_id": "multihop-probe", "tags": [], "fact_semantics": "",
        "supports": f.supports, "support_groups": []
    })
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn write_fact(rest: &str, key: &str, spec: Value) -> Value {
    let (st, body) = post(rest, key, "/v1/facts", spec);
    assert_eq!(st, 200, "fact write: {body}");
    body
}

const AS_OF: &str = "2026-01-10";

type CitationVerificationCache = std::collections::HashMap<String, (crate::verification::CitationPairOutcome, Option<(String, String)>)>;

pub fn run_multihop_probe(out_path: Option<&str>) -> i32 {
    let scenarios = build_scenarios();
    let ncs = nc_scenarios();
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("multihop.db");
    let mut store = mem_core::store::Store::open(&db).expect("store");

    for sc in &scenarios {
        imp(&mut store, &format!("r-direct-{}", sc.id), &format!("direct-{}", sc.id), "alpha", &sc.direct_text);
        imp(&mut store, &format!("r-bridge-{}", sc.id), &format!("bridge-{}", sc.id), "alpha", &sc.bridge_text);
    }
    for nc in &ncs {
        let direct = format!("{} plays {} with the {} at ensemble rehearsals every {} evening", nc.person, nc.instrument, nc.group, nc.weekday);
        let bridge = format!("The {} earned the {} {} in {} as jurors praised their precision", nc.group, nc.year, nc.prize, nc.city);
        // The foreign link's grounding session lives in beta; every other
        // direct session is alpha. Bridge passages are ALWAYS alpha — the
        // negative control isolates the LINK, never the answer's visibility.
        let direct_project = if nc.id == "nc-foreign" { "beta" } else { "alpha" };
        imp(&mut store, &format!("r-direct-{}", nc.id), &format!("direct-{}", nc.id), direct_project, &direct);
        imp(&mut store, &format!("r-bridge-{}", nc.id), &format!("bridge-{}", nc.id), "alpha", &bridge);
    }
    let award_decoys = [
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
        "The cultural foundation endowed a new prize for emerging chamber groups.",
        "A string collective received commendation for their interpretation of romantic repertoire.",
    ];
    for (i, text) in award_decoys.iter().enumerate() {
        imp(&mut store, &format!("r-adecoy-{i}"), &format!("adecoy{i}"), "alpha", text);
    }
    let distractors = [
        "The city council approved a new cycling lane along the riverfront in March.",
        "A bakery on Fifth Street introduced a sourdough subscription service this spring.",
        "The botanical garden extended its orchid exhibition through the summer season.",
        "Local historians published a survey of railway architecture in the valley.",
        "The community pool opened registration for beginner swimming lessons in June.",
        "A cooperative of beekeepers reported record honey yields across the county this year.",
        "The maritime museum unveiled a restored nineteenth century lighthouse lens in April.",
        "Regional chess clubs organized a simultaneous exhibition in the central library.",
        "The observatory announced public viewing nights for the autumn meteor shower.",
        "A neighborhood association planted two hundred native trees along the creek.",
        "The farmers market extended its weekend hours through the harvest season.",
        "Volunteer divers surveyed kelp forest recovery along the northern coastline.",
        "The typography guild hosted a letterpress workshop series in the old print shop.",
        "A heritage railway restored weekend steam service between the two harbor towns.",
        "The astronomy society documented a rare alignment visible from the southern ridge.",
        "A ceramics cooperative opened a shared kiln studio in the renovated warehouse district.",
        "The regional choir prepared a program of folk arrangements for the winter series.",
        "Urban planners published a pedestrian safety audit of the central market streets.",
        "The lighthouse keeper association hosted its annual preservation workshop.",
        "A seed library catalogued heirloom bean varieties for the spring distribution.",
        "The rowing club commissioned a new eight for the upcoming regatta season.",
        "Archivists digitized a century of hand-drawn harbor pilot logs.",
        "The night market vendor collective negotiated extended summer hours.",
        "A glider club mapped new ridge lift routes along the western escarpment.",
        "The tool lending library added a woodworking annex for members.",
        "Hydrologists installed sediment sensors along the upper tributary.",
        "The quilt guild exhibited a century of regional stitching patterns.",
        "A repair café collective expanded to monthly sessions in three neighborhoods.",
        "The ferry authority trialed electric shuttle boats on the harbor crossing.",
        "Amateur mycologists logged a record diversity of autumn fungi in the preserve.",
        "The letterpress museum acquired a working nineteenth century platen press.",
        "A community land trust secured funding for twelve new garden plots.",
        "The orienteering club mapped a permanent course through the pine reserve.",
        "Heritage masons restored the sandstone arch of the old mill race.",
        "The amateur radio society fielded emergency communications drills.",
        "A wetland trust reintroduced native sedges along the tidal marsh.",
        "The folk dance ensemble hosted a midwinter ceilidh in the parish hall.",
        "Astronomy students documented variable star observations for the spring catalog.",
        "The bonsai society curated an exhibition of fifty year specimens.",
        "A gravel cycling collective scouted a hundred mile mixed-terrain route.",
        "The mushroom foraging cooperative published seasonal safety guidelines.",
        "Local printmakers organized a portfolio exchange with a sister city studio.",
        "The riparian restoration crew planted willow stakes along the eroded bank.",
        "A historical fencing salon opened beginner enrollment for the winter term.",
    ];
    for (i, text) in distractors.iter().enumerate() {
        imp(&mut store, &format!("r-distract-{i}"), &format!("distract{i}"), "alpha", text);
    }
    store.rebuild_index().expect("rebuild");
    drop(store);

    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, json!({"keys":{
        "key-alpha":{"installation":"probe-alpha","projects":["alpha"],"owner":true},
        "key-beta":{"installation":"probe-beta","projects":["beta"],"owner":true}
    }}).to_string()).expect("policy");
    // Measurement configuration (mirrors the in-module bridge tests):
    // a compact fused candidate pool, so the answering bridge passage —
    // lexically invisible — genuinely sits outside the L3 pool and the
    // L3-vs-L4 delta measures graph rescue rather than pooling luck.
    // The value is reported verbatim in the probe output.
    // The compact pool is the diagnostic default; an operator measuring the
    // default serving configuration overrides both variables externally
    // (the report's measurement_config must then record the true values).
    if std::env::var("MEM_RERANK_POOL").is_err() {
        std::env::set_var("MEM_RERANK_POOL", "8");
    }
    if std::env::var("MEM_EXPANDED_POOL_FLOOR").is_err() {
        std::env::set_var("MEM_EXPANDED_POOL_FLOOR", "8");
    }
    let server = spawn_server(&db, &policy);
    let rest = server.rest.clone();

    // Positive scenarios: object fact first (so the object entity exists),
    // then the linking fact.
    let mut bridge_pid: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut direct_pid: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for sc in &scenarios {
        let (bp, bt) = revision_passage(&rest, "key-alpha", &format!("r-bridge-{}", sc.id));
        bridge_pid.insert(sc.id.clone(), bp.clone());
        write_fact(&rest, "key-alpha", fact_spec(&FactSpec {
            key: &format!("fact-object-{}", sc.id),
            project: "alpha",
            scope: "",
            subject: &sc.group,
            predicate: &sc.object_predicate,
            object: &sc.object_text,
            object_entity: Some(&sc.object_text),
            valid_from: "2025-01-01",
            supports: vec![support_json(&bp, &bt, &sc.bridge_needle)],
        }));
        let (dp, dt) = revision_passage(&rest, "key-alpha", &format!("r-direct-{}", sc.id));
        direct_pid.insert(sc.id.clone(), dp.clone());
        write_fact(&rest, "key-alpha", fact_spec(&FactSpec {
            key: &format!("fact-link-{}", sc.id),
            project: "alpha",
            scope: "",
            subject: &sc.person,
            predicate: &sc.link_predicate,
            object: &sc.group,
            object_entity: Some(&sc.group),
            valid_from: "2025-01-01",
            supports: vec![support_json(&dp, &dt, &sc.link_needle)],
        }));
    }
    // Negative controls: object facts identical; the LINK is the poisoned variable.
    for nc in &ncs {
        let (bp, bt) = revision_passage(&rest, "key-alpha", &format!("r-bridge-{}", nc.id));
        bridge_pid.insert(nc.id.to_string(), bp.clone());
        write_fact(&rest, "key-alpha", fact_spec(&FactSpec {
            key: &format!("fact-object-{}", nc.id),
            project: "alpha",
            scope: "",
            subject: nc.group,
            predicate: "won_award",
            object: nc.prize,
            object_entity: Some(nc.prize),
            valid_from: "2025-01-01",
            supports: vec![support_json(&bp, &bt, &format!("The {} earned the {} {}", nc.group, nc.year, nc.prize))],
        }));
        let direct_key = if nc.id == "nc-foreign" { "key-beta" } else { "key-alpha" };
        let (dp, dt) = revision_passage(&rest, direct_key, &format!("r-direct-{}", nc.id));
        direct_pid.insert(nc.id.to_string(), dp.clone());
        match nc.id {
            "nc-revoked" => {
                write_fact(&rest, "key-alpha", fact_spec(&FactSpec {
            key: "fact-link-nc-revoked",
            project: "alpha",
            scope: "",
            subject: nc.person,
            predicate: "member_of",
            object: nc.group,
            object_entity: Some(nc.group),
            valid_from: "2025-01-01",
            supports: vec![support_json(&dp, &dt, &format!("{} plays {} with the {}", nc.person, nc.instrument, nc.group))],
        }));
                // Revoke the link's grounding revision through the owner
                // channel: the control name matches the mechanism — the
                // evidence itself is withdrawn, so the link dies as
                // unsupported exactly as a production revocation would
                // kill it.
                let (st, body) = post(&rest, "key-alpha", "/v1/revisions/r-direct-nc-revoked/revoke", json!({
                    "project": "alpha"
                }));
                assert_eq!(st, 200, "revocation accepted: {body}");
            }
            "nc-foreign" => {
                write_fact(&rest, "key-beta", fact_spec(&FactSpec {
            key: "fact-link-nc-foreign",
            project: "beta",
            scope: "",
            subject: nc.person,
            predicate: "member_of",
            object: nc.group,
            object_entity: Some(nc.group),
            valid_from: "2025-01-01",
            supports: vec![support_json(&dp, &dt, &format!("{} plays {} with the {}", nc.person, nc.instrument, nc.group))],
        }));
            }
            "nc-scope" => {
                write_fact(&rest, "key-alpha", fact_spec(&FactSpec {
            key: "fact-link-nc-scope",
            project: "alpha",
            scope: "staging",
            subject: nc.person,
            predicate: "member_of",
            object: nc.group,
            object_entity: Some(nc.group),
            valid_from: "2025-01-01",
            supports: vec![support_json(&dp, &dt, &format!("{} plays {} with the {}", nc.person, nc.instrument, nc.group))],
        }));
            }
            "nc-future" => {
                write_fact(&rest, "key-alpha", fact_spec(&FactSpec {
            key: "fact-link-nc-future",
            project: "alpha",
            scope: "",
            subject: nc.person,
            predicate: "member_of",
            object: nc.group,
            object_entity: Some(nc.group),
            valid_from: "2030-01-01",
            supports: vec![support_json(&dp, &dt, &format!("{} plays {} with the {}", nc.person, nc.instrument, nc.group))],
        }));
            }
            _ => unreachable!(),
        }
    }

    // ---- Measurement loop ----
    let mut mcp = Mcp::spawn(&rest, "key-alpha");
    let mut verification = crate::verification::VerificationReport::default();
    // Run-wide dedupe cache: citations are content-stable, so one unique
    // token is physically opened exactly once per adapter no matter how many
    // responses reference it; every logical reference is still accounted.
    let mut citation_cache: CitationVerificationCache = std::collections::HashMap::new();
    let mut parity_total = 0usize;
    let mut parity_breaks = 0usize;
    let mut search_transport_errors = 0usize;

    // Paired queries run ONCE per tier each — re-issuing the identical query
    // would measure qcache hits rather than retrieval, distorting both the
    // latency samples and the recall measurement. Both scenarios of the pair
    // are then judged against that single response.
    let tiers = ["L3", "L4"];
    let mut lat: [Vec<f64>; 2] = [vec![], vec![]];
    let mut individual_hits = [0usize; 2];
    let mut pair_both_hits = [0usize; 2];
    let mut pair_any_hits = [0usize; 2];
    let mut details: Vec<Value> = Vec::new();

    for pair in scenarios.chunks(2) {
        if pair.len() != 2 {
            continue;
        }
        let query = format!("What do {} and {} have in common?", pair[0].person, pair[1].person);
        let mut row = json!({"pair": [pair[0].id, pair[1].id], "query": query});
        for (ti, tier) in tiers.iter().enumerate() {
            let body = json!({
                "query": query, "as_of": AS_OF, "top_k": 5,
                "adaptive": true, "max_tier": tier, "include_abstained_passages": true,
                "include_execution_trace": true
            });
            let started = Instant::now();
            let (st, raw) = post_raw(&rest, "key-alpha", "/v1/search", body.clone());
            lat[ti].push(started.elapsed().as_secs_f64() * 1000.0);
            let mcp_raw = mcp.tool_raw("search_context", body.clone());
            let parsed = match classify_search_pair(st, &raw, &mcp_raw) {
                SearchPairOutcome::TransportError => {
                    search_transport_errors += 1;
                    eprintln!("  [INCOMPLETE] search {tier} transport/decode error: status={st}");
                    continue;
                }
                SearchPairOutcome::ParityMatch(parsed) => {
                    parity_total += 1;
                    parsed
                }
                SearchPairOutcome::ParityBreak(parsed) => {
                    parity_total += 1;
                    parity_breaks += 1;
                    parsed
                }
            };
            if let Some(pp) = parsed["passages"].as_array() {
                verify_search_citations(&rest, &mut mcp, pp, &mut verification, &mut citation_cache);
            }
            let ids: Vec<&str> = parsed["passages"].as_array().map(|pp| pp.iter().filter_map(|p| p["passage_id"].as_str()).collect()).unwrap_or_default();
            let bridged: Vec<bool> = pair.iter().map(|sc| ids.contains(&bridge_pid[&sc.id].as_str())).collect();
            individual_hits[ti] += bridged.iter().filter(|b| **b).count();
            pair_both_hits[ti] += bridged.iter().all(|b| *b) as usize;
            pair_any_hits[ti] += bridged.iter().any(|b| *b) as usize;
            let t = format!("l{}", &tier[1..2]);
            row[format!("{t}_a_bridged").as_str()] = json!(bridged[0]);
            row[format!("{t}_b_bridged").as_str()] = json!(bridged[1]);
            row[format!("{t}_tier").as_str()] = parsed["execution"]["tier_executed"].clone();
            row[format!("{t}_l4cand").as_str()] = parsed["execution"]["l4_candidates_found"].clone();
            let steps: Vec<String> = parsed["execution"]["steps"].as_array().map(|ss| ss.iter().map(|s| format!("{}:{}:{}", s["tier"].as_str().unwrap_or("?"), s["outcome"].as_str().unwrap_or("?"), s["reason"].as_str().unwrap_or("?"))).collect()).unwrap_or_default();
            row[format!("{t}_steps").as_str()] = json!(steps);
            row[format!("{t}_npass").as_str()] = json!(ids.len());
            row[format!("{t}_ids").as_str()] = json!(ids);
            row[format!("{t}_status").as_str()] = parsed["status"].clone();
        }
        details.push(row);
    }

    // Negative controls: the poisoned link must NEVER bridge the answering
    // passage — at either tier — and strict citation verification plus
    // raw-byte parity apply to these queries exactly as to the positive
    // ones. Controls sharing an identical request body run once and judge
    // both controls against that single response.
    let mut leaks: Vec<String> = Vec::new();
    let nc_query_for = |nc: &NcScenario| -> String {
        match nc.id {
            "nc-revoked" | "nc-foreign" => format!("What do {} and {} have in common?", ncs[0].person, ncs[1].person),
            _ => format!("What do {} and {} have in common?", ncs[2].person, ncs[3].person),
        }
    };
    let mut nc_bodies: Vec<(String, Value, Vec<&NcScenario>)> = Vec::new();
    for nc in &ncs {
        let query = nc_query_for(nc);
        let body = json!({
            "query": query, "as_of": AS_OF, "top_k": 5,
            "adaptive": true, "max_tier": "L4", "include_abstained_passages": true,
            "scope": nc.scope
        });
        let key = format!("{}|{}", nc.scope, query);
        if let Some(entry) = nc_bodies.iter_mut().find(|(k, _, _)| *k == key) {
            entry.2.push(nc);
        } else {
            nc_bodies.push((key, body, vec![nc]));
        }
    }
    for (_, body_tpl, members) in &nc_bodies {
        for tier in ["L3", "L4"] {
            let mut body = body_tpl.clone();
            body["max_tier"] = json!(tier);
            let (st, raw) = post_raw(&rest, "key-alpha", "/v1/search", body.clone());
            let mcp_raw = mcp.tool_raw("search_context", body.clone());
            let parsed = match classify_search_pair(st, &raw, &mcp_raw) {
                SearchPairOutcome::TransportError => {
                    search_transport_errors += 1;
                    eprintln!("  [INCOMPLETE] nc search {tier} transport/decode error: status={st}");
                    continue;
                }
                SearchPairOutcome::ParityMatch(parsed) => {
                    parity_total += 1;
                    parsed
                }
                SearchPairOutcome::ParityBreak(parsed) => {
                    parity_total += 1;
                    parity_breaks += 1;
                    parsed
                }
            };
            if let Some(pp) = parsed["passages"].as_array() {
                verify_search_citations(&rest, &mut mcp, pp, &mut verification, &mut citation_cache);
            }
            let ids: Vec<&str> = parsed["passages"].as_array().map(|pp| pp.iter().filter_map(|p| p["passage_id"].as_str()).collect()).unwrap_or_default();
            for nc in members {
                if ids.contains(&bridge_pid[nc.id].as_str()) {
                    leaks.push(format!("{} at {tier}", nc.id));
                }
            }
        }
    }

    let n = scenarios.len();
    let npairs = n / 2;
    lat[0].sort_by(|x, y| x.partial_cmp(y).unwrap());
    lat[1].sort_by(|x, y| x.partial_cmp(y).unwrap());
    let recall = |hits: usize, denom: usize| hits as f64 / denom as f64;
    let report = json!({
        "kind": "multihop-probe.v1",
        "measurement_config": {
            "candidate_pool": std::env::var("MEM_RERANK_POOL").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(8),
            "expanded_pool_floor": std::env::var("MEM_EXPANDED_POOL_FLOOR").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(8),
            "top_k": 5
        },
        "scenarios": n,
        "pairs": npairs,
        "individual_bridge_recall": {
            "l3": recall(individual_hits[0], n),
            "l4": recall(individual_hits[1], n),
            "delta": recall(individual_hits[1], n) - recall(individual_hits[0], n),
            "l3_hits": individual_hits[0],
            "l4_hits": individual_hits[1],
            "out_of": n
        },
        "pair_both_bridges_recall": {
            "l3": recall(pair_both_hits[0], npairs),
            "l4": recall(pair_both_hits[1], npairs),
            "l3_pairs": pair_both_hits[0],
            "l4_pairs": pair_both_hits[1],
            "out_of": npairs
        },
        "pair_any_bridge_recall": {
            "l3": recall(pair_any_hits[0], npairs),
            "l4": recall(pair_any_hits[1], npairs),
            "l3_pairs": pair_any_hits[0],
            "l4_pairs": pair_any_hits[1],
            "out_of": npairs
        },
        "negative_control_leaks": leaks.len(),
        "leak_detail": leaks,
        "citation_verification": {
            "status": format!("{:?}", verification.status()),
            "evidence_items": verification.evidence_items,
            "citation_references": verification.citation_references,
            "unique_citations": verification.unique_citations,
            "rest_verified": verification.rest_verified,
            "mcp_verified": verification.mcp_verified,
            "identity_matches": verification.identity_matches,
            "invalid_items": verification.invalid_items,
            "citation_transport_errors": verification.citation_transport_errors,
            "transport_affected_references": verification.transport_affected_references,
            "adapter_open_attempts": verification.adapter_open_attempts
        },
        "adapter_parity": {
            "total": parity_total,
            "matched": parity_total - parity_breaks,
            "rate": if parity_total == 0 { 1.0 } else { (parity_total - parity_breaks) as f64 / parity_total as f64 },
            "search_transport_errors": search_transport_errors
        },
        "latency_ms": {
            "l3_p50": percentile(&lat[0], 0.50),
            "l3_p95": percentile(&lat[0], 0.95),
            "l4_p50": percentile(&lat[1], 0.50),
            "l4_p95": percentile(&lat[1], 0.95)
        },
        "details": details
    });

    println!("\nmultihop-probe summary");
    println!("  individual bridge recall : L3 {:.0}% ({}/{})  L4 {:.0}% ({}/{})  delta {:+.0}%",
        recall(individual_hits[0], n) * 100.0, individual_hits[0], n,
        recall(individual_hits[1], n) * 100.0, individual_hits[1], n,
        (recall(individual_hits[1], n) - recall(individual_hits[0], n)) * 100.0);
    println!("  pair both-bridges recall : L3 {:.0}% ({}/{})  L4 {:.0}% ({}/{})",
        recall(pair_both_hits[0], npairs) * 100.0, pair_both_hits[0], npairs,
        recall(pair_both_hits[1], npairs) * 100.0, pair_both_hits[1], npairs);
    println!("  pair any-bridge recall   : L3 {:.0}% ({}/{})  L4 {:.0}% ({}/{})",
        recall(pair_any_hits[0], npairs) * 100.0, pair_any_hits[0], npairs,
        recall(pair_any_hits[1], npairs) * 100.0, pair_any_hits[1], npairs);
    println!("  negative-control leaks   : {}", report["negative_control_leaks"]);
    println!("  citation verification    : {:?} ({} references, {} unique, {} invalid, {} transport errors)",
        verification.status(), verification.citation_references, verification.unique_citations,
        verification.invalid_items, verification.total_transport_errors());
    println!("  adapter raw-byte parity  : {}/{} ({:.0}%)", parity_total - parity_breaks, parity_total, report["adapter_parity"]["rate"].as_f64().unwrap() * 100.0);
    println!("  latency ms               : L3 p50 {:.1} p95 {:.1}   L4 p50 {:.1} p95 {:.1}",
        report["latency_ms"]["l3_p50"].as_f64().unwrap(), report["latency_ms"]["l3_p95"].as_f64().unwrap(),
        report["latency_ms"]["l4_p50"].as_f64().unwrap(), report["latency_ms"]["l4_p95"].as_f64().unwrap());

    drop(server);

    if let Some(path) = out_path {
        std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).expect("write report");
    }

    let code = probe_exit_code(leaks.len(), parity_breaks, search_transport_errors, &verification);
    if code != 0 {
        if !leaks.is_empty() {
            eprintln!("FAIL: negative-control leaks present");
        }
        if verification.invalid_items > 0 {
            eprintln!("FAIL: citation identity mismatch or missing citation");
        }
        if parity_breaks > 0 {
            eprintln!("FAIL: adapter raw-byte parity below 100%");
        }
        if verification.invalid_items == 0
            && (search_transport_errors > 0
                || verification.total_transport_errors() + verification.transport_affected_references > 0)
        {
            eprintln!("INCOMPLETE: adapter transport/decode interference prevented a verdict");
        }
    }
    code
}

#[derive(Debug, PartialEq)]
enum SearchPairOutcome {
    TransportError,
    ParityMatch(Value),
    ParityBreak(Value),
}

/// Classify one paired REST/MCP search exchange without panicking or
/// conflating transport/decode interference with content parity breaks.
fn classify_search_pair(rest_status: u16, rest_raw: &str, mcp_raw: &str) -> SearchPairOutcome {
    if rest_status != 200 {
        return SearchPairOutcome::TransportError;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(rest_raw) else {
        return SearchPairOutcome::TransportError;
    };
    if !parsed["passages"].is_array() {
        return SearchPairOutcome::TransportError;
    }
    let Ok(mcp_parsed) = serde_json::from_str::<Value>(mcp_raw) else {
        return SearchPairOutcome::TransportError;
    };
    if crate::verification::is_adapter_transport_error(&mcp_parsed) {
        return SearchPairOutcome::TransportError;
    }
    if mcp_raw != rest_raw {
        SearchPairOutcome::ParityBreak(parsed)
    } else {
        SearchPairOutcome::ParityMatch(parsed)
    }
}

fn citation_identity_mismatches_hit(
    decoded_identity: &Option<(String, String)>,
    hit_passage_id: &str,
    hit_revision: &str,
) -> bool {
    decoded_identity
        .as_ref()
        .is_some_and(|(passage, revision)| passage != hit_passage_id || revision != hit_revision)
}

fn record_cached_citation_reference(
    verification: &mut crate::verification::VerificationReport,
    token: &str,
    outcome: crate::verification::CitationPairOutcome,
    cached_identity: &Option<(String, String)>,
    hit_passage_id: &str,
    hit_revision: &str,
) {
    verification.record_reference_reused(token, outcome);
    if citation_identity_mismatches_hit(cached_identity, hit_passage_id, hit_revision) {
        verification.invalid_items += 1;
    }
}

fn record_fresh_citation_reference(
    verification: &mut crate::verification::VerificationReport,
    token: &str,
    outcome: crate::verification::CitationPairOutcome,
    decoded_identity: &Option<(String, String)>,
    hit_passage_id: &str,
    hit_revision: &str,
) {
    verification.record_outcome(token, outcome);
    if citation_identity_mismatches_hit(decoded_identity, hit_passage_id, hit_revision) {
        verification.invalid_items += 1;
        eprintln!("  [FAIL] citation {token} resolves to a different passage/revision than the hit that carried it");
    } else if outcome.check() != crate::verification::CitationCheck::Verified {
        eprintln!("  [FAIL] citation {token} failed strict REST+MCP validation");
    }
}

/// Strictly verify the citation of every passage of one search response
/// through BOTH adapters. Missing or empty tokens count as invalid items —
/// never silent skips — and even a token whose REST and MCP payloads agree
/// byte-for-byte is a content failure when the decoded `CitationOpen`'s
/// passage/revision identity differs from the hit that carried it.
fn verify_search_citations(
    rest: &str,
    mcp: &mut Mcp,
    passages: &[Value],
    verification: &mut crate::verification::VerificationReport,
    cache: &mut CitationVerificationCache,
) {
    for p in passages {
        verification.evidence_items += 1;
        let token = p["citation"].as_str().unwrap_or("");
        if token.is_empty() {
            verification.record_missing_citations();
            eprintln!("  [FAIL] passage {} carries no usable citation", p["passage_id"].as_str().unwrap_or("?"));
            continue;
        }
        let hit_pid = p["passage_id"].as_str().unwrap_or("");
        let hit_rev = p["revision"].as_str().unwrap_or("");
        if let Some((outcome, cached_identity)) = cache.get(token).cloned() {
            record_cached_citation_reference(verification, token, outcome, &cached_identity, hit_pid, hit_rev);
            continue;
        }
        let rest_json = match ureq::get(&format!("{rest}/v1/citations/{token}")).set(mem_brand::AUTH_HEADER, "key-alpha").call() {
            Ok(r) => r.into_json::<Value>().unwrap_or(json!({"status": "rest_error"})),
            Err(_) => json!({"status": "rest_error"}),
        };
        let mcp_json = mcp.open(token);
        let outcome = crate::verification::validate_citation_pair_detailed(&rest_json, &mcp_json, token);
        // Beyond REST=MCP agreement, the decoded open must identify the very
        // passage and revision the search hit carried — both adapters
        // agreeing on the wrong passage is still a content failure.
        let decoded_identity = serde_json::from_value::<mem_core::types::CitationOpen>(rest_json.clone())
            .ok()
            .map(|open| (open.passage_id, open.revision));
        record_fresh_citation_reference(verification, token, outcome, &decoded_identity, hit_pid, hit_rev);
        cache.insert(token.to_string(), (outcome, decoded_identity));
    }
}

/// The probe's three-way exit verdict: any content failure — negative-control
/// leaks, parity breaks, citation identity mismatches or missing citations —
/// is exit 1; transport/decode interference without content failure is exit 3;
/// a clean sweep exits 0. Content failure always dominates transport
/// interference because it is positive evidence about the engine.
fn probe_exit_code(
    leaks: usize,
    parity_breaks: usize,
    search_transport_errors: usize,
    verification: &crate::verification::VerificationReport,
) -> i32 {
    let status = if search_transport_errors > 0
        && verification.status() == crate::verification::VerificationStatus::Pass
    {
        crate::verification::VerificationStatus::Incomplete
    } else {
        verification.status()
    };
    crate::verification::gate_verdict(leaks > 0 || parity_breaks > 0, status).exit_code()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification::{validate_citation_pair_detailed, AdapterOutcome, CitationCheck, VerificationReport};

    fn sound_open(token: &str, passage: &str, revision: &str) -> Value {
        json!({
            "citation": token,
            "passage_id": passage,
            "revision": revision,
            "article_id": "a-direct",
            "section": "<lead>",
            "text": "some verbatim passage text",
            "source": {
                "article_id": "a-direct",
                "title": "Direct",
                "publisher": "probe",
                "url": "https://example.invalid/a",
                "revision_url": "https://example.invalid/a/r",
                "license": "cc0"
            },
            "superseded": false
        })
    }

    #[test]
    fn fabricated_mcp_citation_identity_fails() {
        // REST serves the true payload; a fabricated MCP payload echoes the
        // token but names a different passage — both decode as sound typed
        // opens, so only the cross-adapter identity comparison can catch it.
        let rest = sound_open("tok123", "r-direct-a0#p1", "r-direct-a0");
        let mcp = sound_open("tok123", "r-bridge-a0#p1", "r-bridge-a0");
        let outcome = validate_citation_pair_detailed(&rest, &mcp, "tok123");
        assert_eq!(outcome.rest, AdapterOutcome::Valid);
        assert_eq!(outcome.mcp, AdapterOutcome::Valid);
        assert!(!outcome.identity_matches);
        assert_eq!(outcome.check(), CitationCheck::InvalidItem);
        let mut v = VerificationReport::default();
        v.record_outcome("tok123", outcome);
        assert_eq!(probe_exit_code(0, 0, 0, &v), 1, "fabricated identity is a content failure");
    }

    #[test]
    fn missing_or_empty_passage_citation_fails() {
        // The probe treats a surfaced passage without a usable citation as
        // positive proof of failure — record_missing_citations is the exact
        // accounting the measurement loop uses for empty `citation` fields.
        let mut v = VerificationReport::default();
        let tokenless = json!({"passage_id": "p#p1", "citation": ""});
        if tokenless["citation"].as_str().unwrap_or("").is_empty() {
            v.record_missing_citations();
        }
        assert_eq!(v.invalid_items, 1);
        assert_eq!(probe_exit_code(0, 0, 0, &v), 1, "missing citation is a content failure, never skipped");
    }

    #[test]
    fn cached_valid_token_reused_by_mismatched_hit_fails() {
        // Citation tokens are content-stable, but a hit reusing one for a
        // different passage/revision is still an evidence-identity failure:
        // cache reuse must re-check the CURRENT hit identity, not merely the
        // outcome cached for the first hit.
        let outcome = crate::verification::CitationPairOutcome {
            rest: AdapterOutcome::Valid,
            mcp: AdapterOutcome::Valid,
            identity_matches: true,
        };
        let cached_identity = Some(("r-direct-a0#p1".to_string(), "r-direct-a0".to_string()));
        let mut v = VerificationReport::default();
        record_cached_citation_reference(&mut v, "tok123", outcome, &cached_identity, "r-bridge-a0#p1", "r-direct-a0");
        assert_eq!(v.invalid_items, 1);
        assert_eq!(probe_exit_code(0, 0, 0, &v), 1);
    }

    #[test]
    fn adapter_transport_error_yields_exit_3() {
        // A REST transport failure with no content failure anywhere is
        // INCOMPLETE — the run can never be read as either pass or fail.
        let mut v = VerificationReport::default();
        let outcome = crate::verification::CitationPairOutcome {
            rest: AdapterOutcome::TransportError,
            mcp: AdapterOutcome::Valid,
            identity_matches: false,
        };
        v.record_outcome("tok", outcome);
        assert_eq!(probe_exit_code(0, 0, 0, &v), 3);
        // ...but content failure still dominates simultaneous transport noise.
        let mut v2 = v.clone();
        v2.record_missing_citations();
        assert_eq!(probe_exit_code(0, 0, 0, &v2), 1);
        // ...and leaks/parity breaks dominate too.
        assert_eq!(probe_exit_code(1, 0, 0, &v), 1);
        assert_eq!(probe_exit_code(0, 1, 0, &v), 1);
    }

    #[test]
    fn transport_failure_on_fresh_and_cached_paths_stays_exit_3() {
        // `None` means the REST open never decoded at all; the per-adapter
        // outcome already classifies that as transport interference. It is
        // not positive evidence of an identity/content mismatch, and cache
        // reuse must preserve exactly that classification.
        let outcome = crate::verification::CitationPairOutcome {
            rest: AdapterOutcome::TransportError,
            mcp: AdapterOutcome::Valid,
            identity_matches: false,
        };
        let decoded_identity = None;
        let mut fresh = VerificationReport::default();
        record_fresh_citation_reference(&mut fresh, "tok-transport", outcome, &decoded_identity, "p-hit", "r-hit");
        assert_eq!(fresh.invalid_items, 0, "transport failure is never an invalid item");
        assert_eq!(probe_exit_code(0, 0, 0, &fresh), 3);

        let mut cached = VerificationReport::default();
        record_cached_citation_reference(&mut cached, "tok-transport", outcome, &decoded_identity, "p-hit", "r-hit");
        assert_eq!(cached.invalid_items, 0, "cached transport failure stays transport-classified");
        assert_eq!(probe_exit_code(0, 0, 0, &cached), 3);
    }

    #[test]
    fn search_transport_and_decode_errors_yield_exit_3_not_parity_break() {
        let valid_rest = r#"{"status":"ok","passages":[]}"#;
        let mcp_error = r#"{"status":"mcp_error"}"#;
        let v = VerificationReport::default();

        // REST non-200 -> transport error (exit 3), not panic or parity break.
        assert_eq!(classify_search_pair(503, valid_rest, valid_rest), SearchPairOutcome::TransportError);
        assert_eq!(probe_exit_code(0, 0, 1, &v), 3);

        // Malformed REST JSON -> transport error (exit 3).
        assert_eq!(classify_search_pair(200, "{not-json", valid_rest), SearchPairOutcome::TransportError);
        // Missing/non-array `passages` -> transport error (exit 3).
        assert_eq!(classify_search_pair(200, r#"{"status":"ok"}"#, valid_rest), SearchPairOutcome::TransportError);

        // MCP error envelope -> transport error (exit 3).
        assert_eq!(classify_search_pair(200, valid_rest, mcp_error), SearchPairOutcome::TransportError);
        assert_eq!(probe_exit_code(0, 0, 1, &v), 3);

        // Valid disagreeing REST/MCP search bodies -> parity break (exit 1),
        // dominating simultaneous search transport noise.
        let alt_rest = r#"{"status":"ok","passages":[{"passage_id":"p1"}]}"#;
        assert!(matches!(classify_search_pair(200, valid_rest, alt_rest), SearchPairOutcome::ParityBreak(_)));
        assert_eq!(probe_exit_code(0, 1, 0, &v), 1);
        assert_eq!(probe_exit_code(0, 1, 1, &v), 1);
    }

}
