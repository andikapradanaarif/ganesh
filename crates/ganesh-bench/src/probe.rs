//! The `probe` subcommand: per-question diagnostics against a live store,
//! extracted from main.rs under the A+ modularity standard — pure move.

use crate::KeyFile;
use ganesh_core::store::Store;
use ganesh_core::types::Manifest;

pub(crate) fn probe(questions_path: &str, corpus_dir: &str) {
    use ganesh_core::search::{search_debug, RetrievalConfig};
    let manifest_text = std::fs::read_to_string(format!("{corpus_dir}/manifest.json")).expect("manifest");
    let manifest: Manifest = serde_json::from_str(&manifest_text).expect("parse manifest");
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = Store::open(&tmp.path().join("probe.db")).expect("open");
    for entry in &manifest.articles {
        let bytes = std::fs::read(format!("{corpus_dir}/{}", entry.file)).unwrap();
        let _ = store.import_snapshot(entry, &bytes).expect("import");
    }
    store.rebuild_index().expect("rebuild");
    let key_text = std::fs::read_to_string(questions_path).expect("questions");
    let key: KeyFile = serde_json::from_str(&key_text).expect("parse questions");
    let cfg = RetrievalConfig::default();
    // Development-only acceptance diagnostic (issue #163). For each question:
    // candidate pool, selected top three, acceptance decision with the exact
    // reasons and sentence spans it relied on, and — joining the key on the
    // evaluator side only — whether acceptable passages ever entered the
    // candidate pool or the selection. The service never sees the key.
    println!("qb-mode quantity_binding={} transition_check={}", cfg.quantity_binding, cfg.transition_check);
    for q in &key.questions {
        let (resp, dbg) = search_debug(&store, &q.question, "probe", &cfg).expect("probe store read");
        println!("== {} [{}] expect={} got={}", q.id, q.question, q.expected_status, resp.status);
        println!("   intent:     {:?} weights s:{:.2} l:{:.2} m:{:.2} t:{:.2} c:{:.2} p:{:.2} semantic={}",
            dbg.intent,
            dbg.intent_weights.single,
            dbg.intent_weights.list_or_count,
            dbg.intent_weights.multi_hop,
            dbg.intent_weights.temporal,
            dbg.intent_weights.current_state,
            dbg.intent_weights.preference_inference,
            dbg.intent_weights.semantic_used);
        let cands: Vec<String> = dbg.candidates.iter().take(10).map(|(id, s)| format!("{id}({s:.2})")).collect();
        println!("   candidates: {}", cands.join(" "));
        println!("   selected:   {}", dbg.selected.join(" "));
        let rrs: Vec<String> = dbg.rerank_scores.iter().take(10).map(|(id, s)| format!("{id}({s:.3})")).collect();
        println!("   rerank:     {}", rrs.join(" "));
        println!("   coverage:   u:{:.2} iu:{:.2} unmatched: {}", dbg.union_coverage, dbg.idf_union_coverage, dbg.unmatched_terms.join(","));
        println!("   decision:   {} | {}", dbg.trace.decision, dbg.trace.reasons.join(" ; "));
        for m in &dbg.trace.quantity_mentions {
            println!("   qty: {} `{}` bound=[{}] excl={} | {}",
                m.passage_id, m.token, m.bound_terms.join(","),
                m.exclusion.clone().unwrap_or_else(|| "-".into()),
                if m.sentence.len() > 110 { format!("{}…", &m.sentence[..110]) } else { m.sentence.clone() });
        }
        for sp in &dbg.trace.state_spans {
            println!("   state: {} class={} neg={} env={} obj=[{}] | {}",
                sp.passage_id, sp.cue_class, sp.negated,
                sp.environment.clone().unwrap_or_else(|| "-".into()),
                sp.object_terms.join(","),
                if sp.sentence.len() > 110 { format!("{}…", &sp.sentence[..110]) } else { sp.sentence.clone() });
        }
        // Evaluator-side key join: did the evidence needed by the key ever
        // enter the candidate pool / the final selection?
        let mut acceptable: Vec<String> = Vec::new();
        for f in &q.required_facts {
            acceptable.extend(f.acceptable.clone());
        }
        if !acceptable.is_empty() {
            for a in &acceptable {
                let rank = dbg.candidates.iter().position(|(id, _)| id == a).map(|i| i + 1);
                let in_sel = dbg.selected.iter().any(|id| id == a);
                println!("   key {}: pool-rank={} in-selection={}", a, rank.map(|r| r.to_string()).unwrap_or_else(|| "ABSENT".into()), in_sel);
            }
        }
    }
}
