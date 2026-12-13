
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
    fn blip_caption_is_preserved_verbatim_in_turn_text() {
        let turn = json!({"text":"Look at this.", "blip_caption":"a red kite over the beach"});
        let body = turn_text_with_blip(&turn);
        assert_eq!(body, "Look at this. [Image: a red kite over the beach]");
        let transcript = format!("Conversation test session_1 on 2023-05-08\n\n[D1] [2023-05-08] Alice: {body}\n");
        let passages = ganesh_core::segment::segment(&transcript);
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
