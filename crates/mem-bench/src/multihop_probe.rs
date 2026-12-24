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
        let project = if nc.id == "nc-foreign" { "beta" } else { "alpha" };
        // The foreign link's grounding session lives in beta; every other
        // direct session is alpha. Bridge passages are ALWAYS alpha — the
        // negative control isolates the LINK, never the answer's visibility.
        let direct_project = if nc.id == "nc-foreign" { "beta" } else { "alpha" };
        let _ = project;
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
    std::env::set_var("MEM_RERANK_POOL", "8");
    std::env::set_var("MEM_EXPANDED_POOL_FLOOR", "8");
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
                let receipt = write_fact(&rest, "key-alpha", fact_spec(&FactSpec {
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
                // Retract the linking belief through the owner feedback channel.
                let fid = receipt["fact_id"].as_str().expect("fact id in receipt");
                let (st, body) = post(&rest, "key-alpha", "/v1/feedback", json!({
                    "kind": "belief", "project": "alpha", "fact_id": fid, "action": "retract", "reason": "multihop probe negative control"
                }));
                assert_eq!(st, 200, "retraction accepted: {body}");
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
    let mut l3_lat: Vec<f64> = Vec::new();
    let mut l4_lat: Vec<f64> = Vec::new();
    let mut l3_recall = 0usize;
    let mut l4_recall = 0usize;
    let mut parity_total = 0usize;
    let mut parity_ok = 0usize;
    let mut citations_total = 0usize;
    let mut citations_ok = 0usize;
    let mut details: Vec<Value> = Vec::new();

    let open_citation = |token: &str, mcp: &mut Mcp| -> bool {
        let mut req = ureq::get(&format!("{rest}/v1/citations/{token}"));
        req = req.set(mem_brand::AUTH_HEADER, "key-alpha");
        let rest_ok = req.call().map(|r| r.status() == 200).unwrap_or(false);
        let mcp_resp = mcp.open(token);
        let mcp_ok = mcp_resp.get("passage").is_some() || mcp_resp.get("span").is_some() || mcp_resp.get("text").is_some();
        rest_ok && mcp_ok
    };

    // Pair the scenarios: each pair-query names two people and asks what
    // they have in common — structurally MultiHop, so L4 escalation is
    // deterministic, and the answer genuinely requires both 2-hop chains.
    let mut pair_query: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for pair in scenarios.chunks(2) {
        if pair.len() == 2 {
            let q = format!("What do {} and {} have in common?", pair[0].person, pair[1].person);
            pair_query.insert(pair[0].id.clone(), q.clone());
            pair_query.insert(pair[1].id.clone(), q);
        }
    }
    for sc in &scenarios {
        let query = pair_query[&sc.id].clone();
        let mut row = json!({"id": sc.id, "query": query});
        for (tier, lat, recall) in [("L3", &mut l3_lat, &mut l3_recall), ("L4", &mut l4_lat, &mut l4_recall)] {
            let body = json!({
                "query": query, "as_of": AS_OF, "top_k": 5,
                "adaptive": true, "max_tier": tier, "include_abstained_passages": true,
                "include_execution_trace": true
            });
            let started = Instant::now();
            let (st, raw) = post_raw(&rest, "key-alpha", "/v1/search", body.clone());
            lat.push(started.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(st, 200, "search {tier}: {raw}");
            // REST=MCP raw-byte parity on the identical request.
            parity_total += 1;
            let mcp_text = mcp.tool_raw("search_context", body.clone());
            if mcp_text == raw {
                parity_ok += 1;
            }
            let parsed: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
            let ids: Vec<&str> = parsed["passages"].as_array().map(|pp| pp.iter().filter_map(|p| p["passage_id"].as_str()).collect()).unwrap_or_default();
            let bridged = ids.contains(&bridge_pid[&sc.id].as_str());
            if bridged {
                *recall += 1;
            }
            row[format!("l{}_bridged", &tier[1..2]).as_str()] = json!(bridged);
            row[format!("l{}_tier", &tier[1..2]).as_str()] = parsed["execution"]["tier_executed"].clone();
            row[format!("l{}_l4cand", &tier[1..2]).as_str()] = parsed["execution"]["l4_candidates_found"].clone();
            let steps: Vec<String> = parsed["execution"]["steps"].as_array().map(|ss| ss.iter().map(|s| format!("{}:{}:{}", s["tier"].as_str().unwrap_or("?"), s["outcome"].as_str().unwrap_or("?"), s["reason"].as_str().unwrap_or("?"))).collect()).unwrap_or_default();
            row[format!("l{}_steps", &tier[1..2]).as_str()] = json!(steps);
            row[format!("l{}_npass", &tier[1..2]).as_str()] = json!(ids.len());
            row[format!("l{}_ids", &tier[1..2]).as_str()] = json!(ids);
            row[format!("l{}_status", &tier[1..2]).as_str()] = parsed["status"].clone();
            // Every citation in the response opens through BOTH adapters.
            for p in parsed["passages"].as_array().unwrap_or(&vec![]) {
                let token = p["citation"].as_str().unwrap_or("");
                if token.is_empty() {
                    continue;
                }
                citations_total += 1;
                if open_citation(token, &mut mcp) {
                    citations_ok += 1;
                }
            }
        }
        details.push(row);
    }

    // Negative controls: the poisoned link must NEVER bridge the answering
    // passage — at either tier.
    let mut leaks: Vec<String> = Vec::new();
    let nc_pair_query: std::collections::HashMap<&str, String> = [
        ("nc-revoked", format!("What do {} and {} have in common?", ncs[0].person, ncs[1].person)),
        ("nc-foreign", format!("What do {} and {} have in common?", ncs[0].person, ncs[1].person)),
        ("nc-scope", format!("What do {} and {} have in common?", ncs[2].person, ncs[3].person)),
        ("nc-future", format!("What do {} and {} have in common?", ncs[2].person, ncs[3].person)),
    ].into_iter().collect();
    for nc in &ncs {
        for tier in ["L3", "L4"] {
            let body = json!({
                "query": nc_pair_query[nc.id], "as_of": AS_OF, "top_k": 5,
                "adaptive": true, "max_tier": tier, "include_abstained_passages": true,
                "scope": nc.scope
            });
            let (st, raw) = post_raw(&rest, "key-alpha", "/v1/search", body.clone());
            assert_eq!(st, 200, "nc search: {raw}");
            let parsed: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
            let ids: Vec<&str> = parsed["passages"].as_array().map(|pp| pp.iter().filter_map(|p| p["passage_id"].as_str()).collect()).unwrap_or_default();
            if ids.contains(&bridge_pid[nc.id].as_str()) {
                leaks.push(format!("{} at {tier}", nc.id));
            }
        }
    }

    l3_lat.sort_by(|x, y| x.partial_cmp(y).unwrap());
    l4_lat.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let n = scenarios.len();
    let l3_rate = l3_recall as f64 / n as f64;
    let l4_rate = l4_recall as f64 / n as f64;
    let report = json!({
        "kind": "multihop-probe.v1",
        "measurement_config": { "candidate_pool": 8, "expanded_pool_floor": 8, "top_k": 5 },
        "scenarios": n,
        "indirect_bridge_recall": {
            "l3": l3_rate,
            "l4": l4_rate,
            "delta": l4_rate - l3_rate,
            "l3_hits": l3_recall,
            "l4_hits": l4_recall
        },
        "negative_control_leaks": leaks.len(),
        "leak_detail": leaks,
        "citation_resolution": {
            "total": citations_total,
            "opened": citations_ok,
            "rate": if citations_total == 0 { 1.0 } else { citations_ok as f64 / citations_total as f64 }
        },
        "adapter_parity": {
            "total": parity_total,
            "matched": parity_ok,
            "rate": if parity_total == 0 { 1.0 } else { parity_ok as f64 / parity_total as f64 }
        },
        "latency_ms": {
            "l3_p50": percentile(&l3_lat, 0.50),
            "l3_p95": percentile(&l3_lat, 0.95),
            "l4_p50": percentile(&l4_lat, 0.50),
            "l4_p95": percentile(&l4_lat, 0.95)
        },
        "details": details
    });

    println!("\nmultihop-probe summary");
    println!("  indirect bridge recall : L3 {:.0}% ({}/{})  L4 {:.0}% ({}/{})  delta {:+.0}%",
        l3_rate * 100.0, l3_recall, n, l4_rate * 100.0, l4_recall, n, (l4_rate - l3_rate) * 100.0);
    println!("  negative-control leaks : {}", report["negative_control_leaks"]);
    println!("  citation resolution    : {}/{} ({:.0}%)", citations_ok, citations_total, report["citation_resolution"]["rate"].as_f64().unwrap() * 100.0);
    println!("  adapter raw-byte parity: {}/{} ({:.0}%)", parity_ok, parity_total, report["adapter_parity"]["rate"].as_f64().unwrap() * 100.0);
    println!("  latency ms             : L3 p50 {:.1} p95 {:.1}   L4 p50 {:.1} p95 {:.1}",
        report["latency_ms"]["l3_p50"].as_f64().unwrap(), report["latency_ms"]["l3_p95"].as_f64().unwrap(),
        report["latency_ms"]["l4_p50"].as_f64().unwrap(), report["latency_ms"]["l4_p95"].as_f64().unwrap());

    drop(server);

    if let Some(path) = out_path {
        std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).expect("write report");
    }

    let leaks_zero = report["negative_control_leaks"].as_u64().unwrap() == 0;
    let citations_perfect = citations_total > 0 && citations_ok == citations_total;
    let parity_perfect = parity_total > 0 && parity_ok == parity_total;
    if leaks_zero && citations_perfect && parity_perfect {
        0
    } else {
        if !leaks_zero {
            eprintln!("FAIL: negative-control leaks present");
        }
        if !citations_perfect {
            eprintln!("FAIL: citation resolution below 100%");
        }
        if !parity_perfect {
            eprintln!("FAIL: adapter raw-byte parity below 100%");
        }
        1
    }
}
