
    use super::*;
    use crate::mode2::{JudgeTransport, Transport};
    use std::os::unix::fs::PermissionsExt;

    fn write_exe(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().to_string()
    }

    #[test]
    fn locomo_consolidation_failure_exits_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = json!([{
            "sample_id":"convtest",
            "conversation":{
                "speaker_a":"Alice","speaker_b":"Bob",
                "session_1_date_time":"1:56 pm on 8 May, 2023",
                "session_1":[{"speaker":"Alice","text":"I bought a red bicycle on May 8.","dia_id":"D1"}]
            },
            "qa":[{"question":"What color bicycle did Alice buy?","category":1,"evidence":["D1"],"answer":"red"}]
        }]);
        let data = dir.path().join("loco.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        let failing = write_exe(dir.path(), "failproc.py", "#!/usr/bin/env python3\nimport sys\nsys.stdin.read()\nsys.exit(1)\n");
        let runtime = Mode2Runtime {
            consolidator: Some(Transport::Command(failing)),
            consolidate_profile: "coding".into(),
            ..Default::default()
        };
        let out = dir.path().join("fail.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out.to_str().unwrap(), "", &runtime), 3, "consolidation failure must exit INCOMPLETE");
    }

    #[test]
    fn locomo_duplicate_and_empty_sample_ids_are_rejected_exit2() {
        // F7: duplicate sample ids would collapse distinct conversations onto
        // one checkpoint file and silently inflate resumed scores; empty ids
        // sanitize to indistinguishable paths. Both are hard exit-2 data
        // bugs before any work happens.
        let conv = |id: &str| json!({
            "sample_id": id,
            "conversation": {
                "speaker_a":"Alice","speaker_b":"Bob",
                "session_1_date_time":"1:56 pm on 8 May, 2023",
                "session_1":[{"speaker":"Alice","text":"I bought a red bicycle on May 8.","dia_id":"D1"}]
            },
            "qa":[{"question":"What color bicycle did Alice buy?","category":1,"evidence":["D1"],"answer":"red"}]
        });
        for (ids, label) in [(vec!["dup", "dup"], "duplicate"), (vec!["ok-conv", ""], "empty")] {
            let dir = tempfile::tempdir().unwrap();
            let fixture: Vec<Value> = ids.iter().map(|id| conv(id)).collect();
            let data = dir.path().join("loco-dup.json");
            std::fs::write(&data, serde_json::to_string(&json!(fixture)).unwrap()).unwrap();
            let cache = dir.path().join("cache");
            let runtime = Mode2Runtime { resume_qa: true, ..Default::default() };
            let out = dir.path().join("out.json");
            assert_eq!(
                run_locomo(data.to_str().unwrap(), 10, 2, out.to_str().unwrap(), cache.to_str().unwrap(), &runtime),
                2,
                "{label} sample ids must exit 2 before any checkpoint work"
            );
        }
    }

    #[test]
    fn locomo_missing_sample_id_is_rejected_exit2() {
        // F7 polish: a row with a missing/null/non-string sample_id must not
        // silently validate as a synthetic id — it is an empty identity and
        // a hard exit-2 data bug before any checkpoint work.
        let conv = json!({
            "conversation": {
                "speaker_a":"Alice","speaker_b":"Bob",
                "session_1_date_time":"1:56 pm on 8 May, 2023",
                "session_1":[{"speaker":"Alice","text":"I bought a red bicycle on May 8.","dia_id":"D1"}]
            },
            "qa":[{"question":"What color bicycle did Alice buy?","category":1,"evidence":["D1"],"answer":"red"}]
        });
        assert!(conv.get("sample_id").is_none(), "fixture deliberately omits sample_id");
        for (c, label) in [(conv.clone(), "missing"), ({
            let mut c = conv.clone(); c["sample_id"] = json!(null); c
        }, "null"), ({
            let mut c = conv.clone(); c["sample_id"] = json!(42); c
        }, "non-string")] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("loco-noid.json");
            std::fs::write(&data, serde_json::to_string(&json!([c])).unwrap()).unwrap();
            let cache = dir.path().join("cache");
            let runtime = Mode2Runtime { resume_qa: true, ..Default::default() };
            let out = dir.path().join("out.json");
            assert_eq!(
                run_locomo(data.to_str().unwrap(), 10, 1, out.to_str().unwrap(), cache.to_str().unwrap(), &runtime),
                2,
                "{label} sample id must exit 2 before any checkpoint work"
            );
        }
    }

    #[test]
    fn blip_caption_is_preserved_verbatim_in_turn_text() {
        let turn = json!({"text":"Look at this.", "blip_caption":"a red kite over the beach"});
        let body = turn_text_with_blip(&turn);
        assert_eq!(body, "Look at this. [Image: a red kite over the beach]");
        let transcript = format!("Conversation test session_1 on 2023-05-08\n\n[D1] [2023-05-08] Alice: {body}\n");
        let passages = mem_core::segment::segment(&transcript);
        assert!(passages.iter().any(|p| p.text.contains("[Image: a red kite over the beach]")));
        let plain = json!({"text":"No image."});
        assert_eq!(turn_text_with_blip(&plain), "No image.");
    }

    #[test]
    fn locomo_mode2_honest_four_cat_and_five_cat_aggregation() {
        let mut arm = mode2::ArmStats::default();
        arm.record("cat1", false, true);
        arm.record("cat4", false, false);
        arm.record("cat5", true, true);
        let v = locomo_arm_json(&arm);
        assert_eq!(v["overall_4cat_non_adversarial"]["correct"], json!(1));
        assert_eq!(v["overall_4cat_non_adversarial"]["total"], json!(2));
        assert_eq!(v["overall_5cat_full"]["correct"], json!(2));
        assert_eq!(v["overall_5cat_full"]["total"], json!(3));
        assert_eq!(v["cat5_adversarial_accuracy"], json!(1.0));
        assert_eq!(v["cat5_hallucination_rate"], json!(0.0));
    }

    #[test]
    fn locomo_mode2_end_to_end_offline() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = json!([{
            "sample_id":"convtest",
            "conversation":{
                "speaker_a":"Alice","speaker_b":"Bob",
                "session_1_date_time":"1:56 pm on 8 May, 2023",
                "session_1":[
                    {"speaker":"Alice","text":"I bought a red bicycle on May 8.","dia_id":"D1"},
                    {"speaker":"Bob","text":"That sounds useful for commuting.","dia_id":"D2"}
                ]
            },
            "qa":[
                {"question":"What color bicycle did Alice buy?","category":1,"evidence":["D1"],"answer":"red"},
                {"question":"What alien spacecraft did Alice buy?","category":5,"evidence":[],"answer":"no alien spacecraft"}
            ]
        }]);
        let data = dir.path().join("loco.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        let reader = write_exe(dir.path(), "reader.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
assert d['passages'] == [] or 'occurred_at' in d['passages'][0]
if 'alien' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'red bicycle','abstained':False}))
"#);
        let judge = write_exe(dir.path(), "judge.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
p=d['prediction'].lower(); g=d['gold_answer'].lower()
ok=('insufficient' in p) if d['is_adversarial'] else (g.split()[0] in p)
print(json.dumps({'verdict':'CORRECT' if ok else 'WRONG','reason':'mock'}))
"#);
        let proc = write_exe(dir.path(), "proc.py", r#"#!/usr/bin/env python3
import sys,json
sys.stdin.read()
print(json.dumps({
 'evidence':[{'title':'bicycle transcript excerpt','text':'Alice: I bought a red bicycle on May 8.','scope':'','occurred_at':'2023-05-08'}],
 'checkpoints':[],
 'lessons':[{'category':'task','scope':'convtest','use_when':'Use when asked what Alice bought','check_locally':'check the bicycle transcript','what_was_tried':'answering without memory','outcome':'Alice bought a red bicycle','verification_status':'observed','audience':[],'occurred_at':'2023-05-08','supports_evidence_indices':[0]}]
}))
"#);
        let facts_proc = write_exe(dir.path(), "facts_proc.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
target='I bought a red bicycle on May 8.'
out={'facts':[]}
for p in d['passages']:
    if target in p['text']:
        out={'facts':[{
            'subject':'Alice','subject_aliases':[],'entity_kind':'person',
            'predicate':'bought','object_text':'a red bicycle','object_entity':None,
            'slot_cardinality':'single','valid_from':d['occurred_at'],
            'passage_id':p['passage_id'],'quote':target
        }]}
        break
print(json.dumps(out))
"#);
        let payload_log = dir.path().join("reader-payloads.jsonl");
        let facts_reader_body = r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
with open('__PAYLOAD_LOG__','a') as log:
    log.write(json.dumps({
        'retrieval_status':d.get('retrieval_status'),
        'passage_count':len(d.get('passages',[])),
        'passage_ids':[p.get('passage_id') for p in d.get('passages',[])],
        'has_full_context':'full_context' in d,
    })+'\n')
if 'facts' in d:
    assert d['facts'], 'facts profile must deliver grounded facts when present'
    assert d['passages'], 'facts must never displace verbatim passages'
    assert d['facts'][0]['citations'], 'facts must carry citation tokens'
if d.get('retrieval_status') == 'full_context_control':
    assert d['passages'] == [], 'full-context control must not disguise the transcript as a passage'
    assert isinstance(d.get('full_context'), str) and 'red bicycle' in d['full_context'], 'full-context control carries the transcript'
if 'alien' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'red bicycle','abstained':False}))
"#.replace("__PAYLOAD_LOG__", payload_log.to_str().unwrap());
        let facts_reader = write_exe(dir.path(), "facts_reader.py", &facts_reader_body);
        let m1 = Mode2Runtime { reader: None, judge: None, consolidator: None , ..Default::default() };
        let out1 = dir.path().join("m1.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out1.to_str().unwrap(), "", &m1), 0);
        let r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        assert_eq!(r1["provider_calls"], json!(0));
        assert_eq!(r1["aggregate"]["questions_selected"], json!(2));
        assert_eq!(r1["aggregate"]["questions_attempted"], json!(2));
        assert_eq!(r1["aggregate"]["questions_scored"], json!(2));
        assert_eq!(r1["aggregate"]["questions_failed_instrumentation"], json!(0));
        assert_eq!(r1["aggregate"]["instrument_errors"], json!(0));

        let runtime = Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Command(judge.clone())),
            consolidator: None,
            ..Default::default()
        };
        let out2 = dir.path().join("m2a.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out2.to_str().unwrap(), "", &runtime), 0);
        let r2: Value = serde_json::from_str(&std::fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(r2["provider_calls"]["reader_calls"], json!(2));
        assert_eq!(r2["provider_calls"]["judge_calls"], json!(2));
        assert!(r2["mode2"]["arms"]["verbatim-only"]["overall_4cat_non_adversarial"]["total"].as_u64().unwrap() == 1);
        assert!(r2["aggregate"]["citations_ok"].as_u64().unwrap() <= r2["aggregate"]["citations_checked"].as_u64().unwrap());

        let runtime_b = Mode2Runtime {
            reader: Some(Transport::Command(reader)),
            judge: Some(JudgeTransport::Command(judge.clone())),
            consolidator: Some(Transport::Command(proc)),
            consolidate_profile: "coding".into(),
            ..Default::default()
        };
        let out3 = dir.path().join("m2b.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out3.to_str().unwrap(), "", &runtime_b), 0);
        let r3: Value = serde_json::from_str(&std::fs::read_to_string(&out3).unwrap()).unwrap();
        assert_eq!(r3["provider_calls"]["consolidator_calls"], json!(1));
        assert!(r3["mode2"]["arms"].get("verbatim+facts-only").is_none());
        assert_eq!(r3["provider_calls"]["reader_calls"], 4);
        assert!(r3["mode2"]["arms"]["consolidated+verbatim"]["overall_5cat_full"]["total"].as_u64().unwrap() == 2);
        assert!(r3["mode2"]["consolidation"][0]["result"]["verification"]["chronology_ok"].as_bool().unwrap());

        let runtime_facts = Mode2Runtime {
            reader: Some(Transport::Command(facts_reader)),
            judge: Some(JudgeTransport::Command(judge)),
            consolidator: Some(Transport::Command(facts_proc)),
            consolidate_profile: "facts".into(),
            strict_control: true,
            full_context_control: true,
            ..Default::default()
        };
        let out4 = dir.path().join("m2facts.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 1, out4.to_str().unwrap(), "", &runtime_facts), 0);
        let r4: Value = serde_json::from_str(&std::fs::read_to_string(&out4).unwrap()).unwrap();
        assert_eq!(r4["aggregate"]["instrument_errors"], json!(0), "facts dual-tier run has zero instrument errors: {r4}");
        assert_eq!(r4["provider_calls"]["consolidator_calls"], json!(1), "one bounded extraction call for one session");
        assert_eq!(r4["provider_calls"]["reused_identical_payload_outcomes"], 2);
        assert_eq!(r4["provider_calls"]["reader_calls"], 8);
        assert_eq!(r4["provider_calls"]["judge_calls"], 8);
        for row in r4["conversations"][0]["qa_rows"].as_array().unwrap() {
            assert_eq!(row["mode2"]["consolidated+verbatim"], row["mode2"]["verbatim+facts-only"]);
        }
        let unique = r4["aggregate"]["unique_citations_opened"].as_u64().unwrap();
        assert!(unique > 0 && unique < r4["aggregate"]["citations_checked"].as_u64().unwrap());
        assert_eq!(r4["mode2"]["consolidation"][0]["result"]["report"]["profile"], json!("facts"));
        assert_eq!(r4["mode2"]["consolidation"][0]["result"]["report"]["inserted"], json!(1));
        assert!(r4["mode2"]["arms"]["strict-verbatim"].is_object(), "strict control arm reported");
        assert!(r4["mode2"]["arms"]["full-context-control"].is_object(), "full-context control arm reported");
        let payloads: Vec<Value> = std::fs::read_to_string(&payload_log).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let full: Vec<&Value> = payloads.iter().filter(|p| p["retrieval_status"] == "full_context_control").collect();
        assert_eq!(full.len(), 2, "one shared-schema full-context reader call per question: {payloads:?}");
        assert!(full.iter().all(|p| p["passage_count"] == 0 && p["has_full_context"] == true), "full-control payload contract: {full:?}");
        assert!(payloads.iter().all(|p| !p["passage_ids"].as_array().unwrap().iter().any(|id| id == "full-context")), "transcript is never wrapped in a fake retrieved passage: {payloads:?}");
        assert_eq!(r4["aggregate"]["citations_ok"], r4["aggregate"]["citations_checked"], "every passage and fact citation verifies");
    }

    // ------------------------------------------------------------------
    // Concurrency-equivalence and checkpoint-resume tests
    // ------------------------------------------------------------------

    fn write_counting_reader(dir: &std::path::Path, log: &std::path::Path) -> String {
        let body = r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
with open('__LOG__','a') as f:
    f.write(json.dumps({'q':d.get('question','')})+'\n')
if 'alien' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'red bicycle','abstained':False}))
"#.replace("__LOG__", log.to_str().unwrap());
        write_exe(dir, "counting_reader.py", &body)
    }

    fn write_mock_judge(dir: &std::path::Path) -> String {
        write_exe(dir, "judge.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
p=d['prediction'].lower(); g=d['gold_answer'].lower()
ok=('insufficient' in p) if d['is_adversarial'] else (g.split()[0] in p)
print(json.dumps({'verdict':'CORRECT' if ok else 'WRONG','reason':'mock'}))
"#)
    }

    fn write_facts_proc(dir: &std::path::Path) -> String {
        write_exe(dir, "facts_proc.py", r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
out={'facts':[]}
for p in d['passages']:
    if 'bicycle' in p['text']:
        out={'facts':[{
            'subject':'Alice','subject_aliases':[],'entity_kind':'person',
            'predicate':'bought','object_text':'a red bicycle','object_entity':None,
            'slot_cardinality':'single','valid_from':d['occurred_at'],
            'passage_id':p['passage_id'],'quote':'bicycle'
        }]}
        break
print(json.dumps(out))
"#)
    }

    fn two_conv_fixture(dir: &std::path::Path) -> std::path::PathBuf {
        let conv = |id: &str, color: &str| json!({
            "sample_id": id,
            "conversation": {
                "speaker_a":"Alice","speaker_b":"Bob",
                "session_1_date_time":"1:56 pm on 8 May, 2023",
                "session_1":[
                    {"speaker":"Alice","text":format!("I bought a {} bicycle on May 8.", color),"dia_id":"D1"},
                    {"speaker":"Bob","text":"That sounds useful for commuting.","dia_id":"D2"}
                ]
            },
            "qa":[
                {"question":"What color bicycle did Alice buy?","category":1,"evidence":["D1"],"answer":"red"},
                {"question":"When did Alice buy the bicycle?","category":2,"evidence":["D1"],"answer":"May 8"},
                {"question":"What alien spacecraft did Alice buy?","category":5,"evidence":[],"answer":"no alien spacecraft"}
            ]
        });
        let fixture = json!([conv("conv-a", "red"), conv("conv-b", "blue")]);
        let data = dir.join("loco2.json");
        std::fs::write(&data, serde_json::to_string(&fixture).unwrap()).unwrap();
        data
    }

    /// Scrub wall-clock-measured keys so two runs can be compared exactly.
    /// Everything else in the report is a deterministic function of inputs.
    fn scrub_timing(v: &mut Value) {
        let keys = [
            "latency_mean_ms","latency_p50_ms","latency_p95_ms",
            "profile_latency_mean_ms","profile_latency_p50_ms","profile_latency_p95_ms",
            "passage_search_p50_ms","fact_search_p50_ms","profile_build_p50_ms",
            "retrieval_bundle_p50_ms","retrieval_bundle_p95_ms",
            "ingest_total_ms","peak_rss_mb",
        ];
        if let Some(agg) = v.get_mut("aggregate").and_then(|a| a.as_object_mut()) {
            for k in keys { agg.insert(k.to_string(), json!(0)); }
        }
        // eval_concurrency is the independent variable of the equivalence
        // test; the report echoes it as provenance, so normalize it away.
        if let Some(t) = v.get_mut("mode2").and_then(|m| m.get_mut("transports")).and_then(|t| t.as_object_mut()) {
            t.insert("eval_concurrency".to_string(), json!(0));
        }
        if let Some(convs) = v.get_mut("conversations").and_then(|c| c.as_array_mut()) {
            for c in convs {
                if let Some(o) = c.as_object_mut() {
                    o.insert("mean_latency_ms".to_string(), json!(0));
                }
            }
        }
    }

    #[test]
    fn locomo_eval_concurrency_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let data = two_conv_fixture(dir.path());
        let log = dir.path().join("reader.log");
        let reader = write_counting_reader(dir.path(), &log);
        let judge = write_mock_judge(dir.path());
        let proc = write_facts_proc(dir.path());
        let cache = dir.path().join("cache");
        let cache_s = cache.to_string_lossy().to_string();

        let mk = |conc: usize| Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Command(judge.clone())),
            consolidator: Some(Transport::Command(proc.clone())),
            consolidate_profile: "facts".into(),
            strict_control: true,
            full_context_control: true,
            eval_concurrency: conc,
            ..Default::default()
        };
        // Warm up the ingest+consolidated caches so both compared runs see
        // identical cache-hit behavior (a cold first run would consolidate
        // while the second reused the cache — a legitimate run-order cache
        // effect unrelated to eval concurrency).
        let warm = dir.path().join("warm.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 2, warm.to_str().unwrap(), &cache_s, &mk(1)), 0);
        let out1 = dir.path().join("c1.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 2, out1.to_str().unwrap(), &cache_s, &mk(1)), 0);
        let out4 = dir.path().join("c4.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 2, out4.to_str().unwrap(), &cache_s, &mk(4)), 0);

        let mut r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        let mut r4: Value = serde_json::from_str(&std::fs::read_to_string(&out4).unwrap()).unwrap();
        scrub_timing(&mut r1);
        scrub_timing(&mut r4);
        assert_eq!(r1, r4, "eval_concurrency 1 vs 4 must produce identical reports modulo wall-clock timing");
        // Explicit spec-mandated invariants, redundant with the full equality
        // but pinning the exact contract by name.
        let arms = &r1["mode2"]["arms"];
        assert_eq!(arms["verbatim-only"]["overall_5cat_full"]["total"], json!(6));
        assert!(r1["provider_calls"]["reader_calls"].as_u64().unwrap() >= 24, "2 convs x 3 questions x 4 arm evals, minus any reused consolidated payloads");
        assert_eq!(r1["aggregate"]["instrument_errors"], json!(0));
        // Row order identical by construction of the equality check; pin qa_rows lengths.
        assert_eq!(r1["conversations"][0]["qa_rows"].as_array().unwrap().len(), 3);
        assert_eq!(r1["conversations"][1]["qa_rows"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn locomo_checkpoint_resume_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let data = two_conv_fixture(dir.path());
        let log = dir.path().join("reader.log");
        let reader = write_counting_reader(dir.path(), &log);
        let judge = write_mock_judge(dir.path());
        let proc = write_facts_proc(dir.path());
        let cache = dir.path().join("cache");
        let cache_s = cache.to_string_lossy().to_string();

        let mk = || Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Command(judge.clone())),
            consolidator: Some(Transport::Command(proc.clone())),
            consolidate_profile: "facts".into(),
            strict_control: true,
            full_context_control: true,
            eval_concurrency: 4,
            resume_qa: true,
            ..Default::default()
        };

        // Warm up ingest+consolidated caches (without checkpointing) so the
        // baseline and every resume see identical consolidation cache-hit
        // behavior — otherwise a recomputed unit would reuse a consolidated
        // cache the uninterrupted baseline had to build, skewing accounting.
        let mut warm_rt = mk();
        warm_rt.resume_qa = false;
        let warm = dir.path().join("warm.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 2, warm.to_str().unwrap(), &cache_s, &warm_rt), 0);

        // Baseline uninterrupted run: populates checkpoints.
        let out_base = dir.path().join("base.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 2, out_base.to_str().unwrap(), &cache_s, &mk()), 0);
        let base: Value = serde_json::from_str(&std::fs::read_to_string(&out_base).unwrap()).unwrap();
        assert_eq!(base["mode2"]["qa_checkpoint_hits"], json!(0), "first run computes everything");
        assert_eq!(base["aggregate"]["instrument_errors"], json!(0));
        let ckdir = cache.join("qa-checkpoints");
        let fp_dirs: Vec<_> = std::fs::read_dir(&ckdir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(fp_dirs.len(), 1, "one fingerprint namespace");
        let units: Vec<_> = std::fs::read_dir(&fp_dirs[0]).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(units.len(), 2, "both conversations checkpointed: {units:?}");

        // Full resume: zero provider invocations, bit-identical report.
        std::fs::write(&log, "").unwrap();
        let out_res = dir.path().join("resumed.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 2, out_res.to_str().unwrap(), &cache_s, &mk()), 0);
        let resumed: Value = serde_json::from_str(&std::fs::read_to_string(&out_res).unwrap()).unwrap();
        assert_eq!(resumed["mode2"]["qa_checkpoint_hits"], json!(2));
        let new_calls = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(new_calls, 0, "checkpointed conversations make zero provider calls");
        assert_eq!(resumed["provider_calls"]["reader_calls"], base["provider_calls"]["reader_calls"], "accounting replays exactly");
        // Every number in a full-resume report is replayed from checkpoints,
        // so the reports are identical except the checkpoint hit counter.
        let mut a = base.clone();
        let mut b = resumed.clone();
        a["mode2"]["qa_checkpoint_hits"] = json!(2);
        b["mode2"]["qa_checkpoint_hits"] = json!(2);
        a["aggregate"]["qa_checkpoint_hits"] = json!(2);
        b["aggregate"]["qa_checkpoint_hits"] = json!(2);
        assert_eq!(a, b, "full-resume report replays bit-exactly");

        // Partial resume: delete one unit checkpoint, confirm exactly that
        // unit is recomputed and the aggregate still matches the baseline.
        let victim = crate::checkpoint::unit_path(&fp_dirs[0], "conv-b");
        assert!(victim.exists(), "unit file named by conversation id");
        std::fs::remove_file(&victim).unwrap();
        std::fs::write(&log, "").unwrap();
        let out_part = dir.path().join("partial.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 10, 2, out_part.to_str().unwrap(), &cache_s, &mk()), 0);
        let partial: Value = serde_json::from_str(&std::fs::read_to_string(&out_part).unwrap()).unwrap();
        assert_eq!(partial["mode2"]["qa_checkpoint_hits"], json!(1));
        let partial_log = std::fs::read_to_string(&log).unwrap();
        let partial_calls = partial_log.lines().count();
        assert!((12..=15).contains(&partial_calls), "only conv-b recomputed: 3 questions x 4-5 arm evals (consolidated payload reuse decides), got {partial_calls}");
        let distinct: std::collections::HashSet<String> = partial_log.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["q"].as_str().unwrap_or("").to_string()).collect();
        assert_eq!(distinct.len(), 3, "exactly conv-b's three questions were re-evaluated");
        let mut x = base.clone();
        let mut y = partial.clone();
        scrub_timing(&mut x);
        scrub_timing(&mut y);
        x["mode2"]["qa_checkpoint_hits"] = json!(1);
        y["mode2"]["qa_checkpoint_hits"] = json!(1);
        x["aggregate"]["qa_checkpoint_hits"] = json!(1);
        y["aggregate"]["qa_checkpoint_hits"] = json!(1);
        assert_eq!(x, y, "partial resume matches uninterrupted baseline modulo live wall-clock timing");

        // Fingerprint invalidation: a different top_k is a different
        // provenance namespace, so nothing is reused.
        let mut alt = mk();
        let out_alt = dir.path().join("alt.json");
        assert_eq!(run_locomo(data.to_str().unwrap(), 5, 2, out_alt.to_str().unwrap(), &cache_s, &alt), 0);
        alt.eval_concurrency = 4;
        let alt_r: Value = serde_json::from_str(&std::fs::read_to_string(&out_alt).unwrap()).unwrap();
        assert_eq!(alt_r["mode2"]["qa_checkpoint_hits"], json!(0), "top_k change invalidates all checkpoints");
    }

    #[test]
    fn locomo_checkpoint_skips_errored_units_and_retries_them() {
        let dir = tempfile::tempdir().unwrap();
        let data = two_conv_fixture(dir.path());
        let log = dir.path().join("reader.log");
        // Reader fails (exit 1) only for conv-b's temporal question, making
        // conv-b an errored unit that must never be checkpointed.
        let body = r#"#!/usr/bin/env python3
import sys,json
d=json.load(sys.stdin)
with open('__LOG__','a') as f:
    f.write(json.dumps({'q':d.get('question','')})+'\n')
if 'blue' in json.dumps(d):
    sys.exit(1)
if 'alien' in d['question'].lower(): print(json.dumps({'answer':'INSUFFICIENT_CONTEXT','abstained':True}))
else: print(json.dumps({'answer':'red bicycle','abstained':False}))
"#.replace("__LOG__", log.to_str().unwrap());
        let reader = write_exe(dir.path(), "flaky_reader.py", &body);
        let judge = write_mock_judge(dir.path());
        let proc = write_facts_proc(dir.path());
        let cache = dir.path().join("cache");
        let cache_s = cache.to_string_lossy().to_string();
        let mk = || Mode2Runtime {
            reader: Some(Transport::Command(reader.clone())),
            judge: Some(JudgeTransport::Command(judge.clone())),
            consolidator: Some(Transport::Command(proc.clone())),
            consolidate_profile: "facts".into(),
            eval_concurrency: 2,
            resume_qa: true,
            ..Default::default()
        };
        let mut warm_rt = mk();
        warm_rt.resume_qa = false;
        let warm = dir.path().join("warm.json");
        let _ = run_locomo(data.to_str().unwrap(), 10, 2, warm.to_str().unwrap(), &cache_s, &warm_rt);
        let out1 = dir.path().join("run1.json");
        // The run itself reports instrument errors (exit 1) — the point is
        // checkpoint behavior, not the exit code.
        let rc = run_locomo(data.to_str().unwrap(), 10, 2, out1.to_str().unwrap(), &cache_s, &mk());
        assert_eq!(rc, 3, "instrument errors surface as INCOMPLETE exit");
        let r1: Value = serde_json::from_str(&std::fs::read_to_string(&out1).unwrap()).unwrap();
        assert!(r1["aggregate"]["instrument_errors"].as_u64().unwrap() > 0);
        let ckdir = cache.join("qa-checkpoints");
        let fp_dirs: Vec<_> = std::fs::read_dir(&ckdir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(fp_dirs.len(), 1);
        let units: Vec<String> = std::fs::read_dir(&fp_dirs[0]).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        let expected_a = crate::checkpoint::unit_path(std::path::Path::new(""), "conv-a").file_name().unwrap().to_string_lossy().to_string();
        assert_eq!(units, vec![expected_a], "only the clean conversation is checkpointed: {units:?}");

        // Resume: conv-a replays, conv-b recomputes (and fails again — the
        // reader is still flaky — but the retry must be observable).
        std::fs::write(&log, "").unwrap();
        let out2 = dir.path().join("run2.json");
        let _ = run_locomo(data.to_str().unwrap(), 10, 2, out2.to_str().unwrap(), &cache_s, &mk());
        let r2: Value = serde_json::from_str(&std::fs::read_to_string(&out2).unwrap()).unwrap();
        assert_eq!(r2["mode2"]["qa_checkpoint_hits"], json!(1));
        let retried = std::fs::read_to_string(&log).unwrap().lines().count();
        assert!(retried > 0, "errored conversation is retried on resume");
        // conv-a had zero invocations: every logged call belongs to conv-b.
        assert!((6..=9).contains(&retried), "conv-b's 3 questions x 2-3 arm evals retried, got {retried}");
    }
// -------------------------------------------------------------------
// H13/H14: retrieval-only adaptive execution — a `--search-mode adaptive
// --max-tier L1` run with no reader genuinely executes adaptive retrieval
// in Mode 1, and the report proves it with arm-separated counts.
// -------------------------------------------------------------------
fn minimal_h13_dataset(dir: &std::path::Path) -> std::path::PathBuf {
    let data = serde_json::json!([{
        "sample_id": "h13-conv",
        "conversation": {
            "speaker_a": "Alice",
            "speaker_b": "Bob",
            "session_1": [
                {"dia_id": "d1", "speaker": "Alice", "text": "I created a small project called Zephyr last month. It is a tiny build tool."},
                {"dia_id": "d2", "speaker": "Bob", "text": "Nice — tell me more about Zephyr some time."}
            ],
            "session_1_date_time": "2026-01-15"
        },
        "qa": [{
            "question": "What project did Alice create?",
            "answer": "Zephyr",
            "category": 1,
            "evidence": ["d1"]
        }]
    }]);
    let path = dir.join("h13-locomo.json");
    std::fs::write(&path, serde_json::to_string(&data).unwrap()).unwrap();
    path
}

#[test]
fn retrieval_only_adaptive_executes_and_reports_arms() {
    let dir = tempfile::tempdir().unwrap();
    let data = minimal_h13_dataset(dir.path());
    let out = dir.path().join("report.json");
    let cache = dir.path().join("cache");
    let m2 = crate::mode2::Mode2Runtime {
        search_adaptive: true,
        max_tier: Some("L1".to_string()),
        ..Default::default()
    };
    let rc = run_locomo(data.to_str().unwrap(), 10, 1, out.to_str().unwrap(), cache.to_str().unwrap(), &m2);
    assert!(rc == 0 || rc == 1, "run completes (rc {rc}) — the scoring verdict is irrelevant here");
    let report: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).expect("report json");
    let agg = &report["aggregate"];
    assert_eq!(agg["requested_search_mode"].as_str(), Some("adaptive"), "requested mode recorded: {agg}");
    assert_eq!(agg["executed_search_mode"].as_str(), Some("adaptive"), "adaptive genuinely executed: {agg}");
    let pass1 = agg["pass1_tier_counts"].as_object().expect("pass1_tier_counts present in the report");
    assert!(
        pass1.values().map(|v| v.as_u64().unwrap_or(0)).sum::<u64>() > 0,
        "pass-1 tier counts populated — adaptive executed in Mode 1: {agg}"
    );
    assert!(
        pass1.contains_key("L0") || pass1.contains_key("L1"),
        "--max-tier L1 caps the ladder at L1 or earlier: {pass1:?}"
    );
    assert!(
        !pass1.contains_key("L2") && !pass1.contains_key("L3") && !pass1.contains_key("L4"),
        "no tier beyond the cap ever executes: {pass1:?}"
    );
}

// S4: retrieval-only Mode 1 must measure legacy and adaptive at the exact
// same effective width — otherwise recall comparisons across search modes are
// width-biased. Both arms record the requested and executed width.
#[test]
fn retrieval_only_width_is_equal_across_search_modes() {
    for adaptive in [false, true] {
        for (requested, executed) in [(4usize, 10u64), (40, 24)] {
            let dir = tempfile::tempdir().unwrap();
            let data = minimal_h13_dataset(dir.path());
            let out = dir.path().join("report.json");
            let cache = dir.path().join("cache");
            let m2 = crate::mode2::Mode2Runtime {
                search_adaptive: adaptive,
                ..Default::default()
            };
            let rc = run_locomo(data.to_str().unwrap(), requested, 1, out.to_str().unwrap(), cache.to_str().unwrap(), &m2);
            assert!(rc == 0 || rc == 1, "run completes (rc {rc})");
            let report: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).expect("report json");
            let agg = &report["aggregate"];
            assert_eq!(agg["requested_top_k"].as_u64(), Some(requested as u64), "requested width recorded verbatim: {agg}");
            assert_eq!(
                agg["executed_top_k"].as_u64(), Some(executed),
                "executed Mode-1 width is requested.max(10) clamped to the server ceiling 24 in the {} arm: {agg}",
                if adaptive { "adaptive" } else { "legacy" }
            );
        }
    }
}

#[test]
fn retrieval_only_legacy_never_claims_adaptive() {
    let dir = tempfile::tempdir().unwrap();
    let data = minimal_h13_dataset(dir.path());
    let out = dir.path().join("report.json");
    let cache = dir.path().join("cache");
    let m2 = crate::mode2::Mode2Runtime::default();
    let rc = run_locomo(data.to_str().unwrap(), 10, 1, out.to_str().unwrap(), cache.to_str().unwrap(), &m2);
    assert!(rc == 0 || rc == 1, "run completes (rc {rc})");
    let report: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).expect("report json");
    let agg = &report["aggregate"];
    assert_eq!(agg["requested_search_mode"].as_str(), Some("legacy"));
    assert_eq!(agg["executed_search_mode"].as_str(), Some("legacy"), "legacy never masquerades as adaptive: {agg}");
    assert!(
        agg.get("pass1_tier_counts").is_none() || agg["pass1_tier_counts"].as_object().map(|m| m.is_empty()).unwrap_or(true),
        "legacy carries no adaptive tier evidence: {agg}"
    );
}
