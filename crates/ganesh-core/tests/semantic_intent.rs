//! Offline semantic-intent retrieval checks. This integration binary is the
//! only test process that points the model loaders at the real local ONNX
//! artifacts; on model-less CI it exits early, while developer/evaluation
//! machines exercise the production embedder and reranker end to end.

use ganesh_core::citation::sha256_hex;
use ganesh_core::search::{evaluate_view, fetch_phase, search_debug, search_full, RetrievalConfig};
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;

fn configure_local_models() -> bool {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures");
    std::env::set_var("GANESH_EMBEDDER_MODEL_DIR", format!("{root}/embedder-model"));
    std::env::set_var("GANESH_RERANKER_MODEL_DIR", format!("{root}/reranker-model"));
    std::env::set_var("GANESH_QA_VERIFIER_MODEL_DIR", format!("{root}/qa-verifier-model"));
    std::path::Path::new(&format!("{root}/embedder-model/model-int8.onnx")).exists()
        && std::path::Path::new(&format!("{root}/reranker-model/model-int8.onnx")).exists()
        && ganesh_core::embed::available()
        && ganesh_core::rerank::available()
}

fn entry(revision: &str, occurred_at: &str, text: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: format!("article-{revision}"),
        title: "personal memory".into(),
        pageid: 0,
        revision: revision.into(),
        revision_url: String::new(),
        publisher: "test".into(),
        url: String::new(),
        license: "CC0".into(),
        license_url: String::new(),
        permission: "test".into(),
        retrieved: String::new(),
        bytes: text.len() as u64,
        sha256: sha256_hex(text.as_bytes()),
        file: String::new(),
        family: String::new(),
        effective_from: None,
        effective_until: None,
        occurred_at: Some(occurred_at.into()),
        author: "owner".into(),
        source_type: "chat".into(),
        project: "public".into(),
        scope: String::new(),
        authority: 0,
        supersedes: None,
        supersede_mode: String::new(),
        claim_key: String::new(),
        audience: String::new(),
        supports: vec![],
    }
}

fn import(store: &mut Store, revision: &str, occurred_at: &str, text: &str) {
    let e = entry(revision, occurred_at, text);
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn memory_store(dir: &tempfile::TempDir) -> Store {
    let mut store = Store::open(&dir.path().join("semantic.db")).expect("open");
    import(&mut store, "run breakfast", "2025-03-03", "I ran 5 miles this morning and ate oatmeal with berries.");
    import(&mut store, "lunch", "2025-03-03", "I had a sandwich and soup for lunch at my desk.");
    import(&mut store, "nyc", "2024-01-05", "I live in New York City. My apartment is close to the subway, my commute is easy, and I know the neighborhood well.");
    import(&mut store, "austin", "2025-06-10", "I moved to Austin and now live there.");
    import(&mut store, "melanie music", "2025-04-12", "Melanie plays clarinet and loves nature landscapes.");
    import(&mut store, "melanie errands", "2025-04-13", "Melanie bought groceries and talked about a busy week at work.");
    import(&mut store, "cooking", "2025-02-11", "We talked about recipes, restaurants, and weekend cooking plans.");
    import(&mut store, "books", "2025-02-12", "A friend recommended several mystery novels and a long biography.");
    store.rebuild_index().expect("rebuild");
    store
}

fn soft_cfg() -> RetrievalConfig {
    RetrievalConfig {
        top_k: 10,
        include_abstained_passages: true,
        ..RetrievalConfig::default()
    }
}

fn ids(resp: &ganesh_core::types::SearchResponse) -> Vec<&str> {
    resp.passages.iter().map(|p| p.passage_id.as_str()).collect()
}

#[test]
fn semantic_paraphrase_current_state_preference_and_entrypoint_parity() {
    if !configure_local_models() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = memory_store(&dir);
    let cfg = soft_cfg();
    let projects = vec!["public".to_string()];
    let as_of = "2026-01-01";

    for (query, expected) in [
        ("What did I eat after exercising?", ganesh_core::search::plan::QueryIntent::Temporal),
        ("Could she get into jazz?", ganesh_core::search::plan::QueryIntent::PreferenceInference),
        ("Where is he living these days?", ganesh_core::search::plan::QueryIntent::CurrentState),
        ("What are the benefits?", ganesh_core::search::plan::QueryIntent::ListOrCount),
        ("What does Alice like?", ganesh_core::search::plan::QueryIntent::PreferenceInference),
        ("What do both friends enjoy?", ganesh_core::search::plan::QueryIntent::MultiHop),
        ("What is the capital of France?", ganesh_core::search::plan::QueryIntent::Single),
    ] {
        let (_resp, intent_debug) = search_debug(&store, query, "public", &cfg).expect("intent search_debug");
        assert_eq!(intent_debug.intent, expected, "hybrid intent mismatch for {query}: {:?}", intent_debug.intent_weights);
        assert!(intent_debug.intent_weights.semantic_used, "real embedder path must mark semantic use for {query}");
    }

    let paraphrase = search_full(&store, "What did I eat after exercise?", &projects, as_of, 10, "", &cfg).expect("paraphrase search");
    let paraphrase_ids = ids(&paraphrase);
    assert!(
        paraphrase_ids.iter().take(5).any(|id| *id == "run breakfast#p1"),
        "pure-dense paraphrase evidence must be in the top wide results: {paraphrase_ids:?}"
    );

    let current = search_full(&store, "Where do I live now?", &projects, as_of, 10, "", &cfg).expect("current-state search");
    let current_ids = ids(&current);
    let austin = current_ids.iter().position(|id| *id == "austin#p1").expect("Austin current-state evidence missing");
    let nyc = current_ids.iter().position(|id| *id == "nyc#p1").expect("NYC older-state evidence missing");
    assert!(austin < nyc, "newer brief Austin state must outrank older verbose NYC state: {current_ids:?}");

    let preference = search_full(
        &store,
        "Would Melanie likely enjoy Vivaldi's Four Seasons?",
        &projects,
        as_of,
        10,
        "",
        &cfg,
    ).expect("preference search");
    let preference_ids = ids(&preference);
    assert!(
        preference_ids.iter().take(5).any(|id| *id == "melanie music#p1"),
        "clarinet/nature profile evidence must be retrieved for the music-preference inference: {preference_ids:?}"
    );

    let parity_query = "What activities has Melanie enjoyed?";
    let qvec = ganesh_core::embed::embed_query(parity_query);
    let (view, effective_cfg) = fetch_phase(&store, parity_query, qvec.as_deref(), &projects, as_of, 10, "", &cfg).expect("fetch phase");
    let view = view.expect("view");
    let (fetch_resp, fetch_debug) = evaluate_view(&view, parity_query, "public", &effective_cfg);
    let full = search_full(&store, parity_query, &projects, as_of, 10, "", &cfg).expect("search_full");
    let (_debug_resp, debug) = search_debug(&store, parity_query, "public", &cfg).expect("search_debug");
    assert_eq!(ids(&fetch_resp), ids(&full), "fetch/evaluate and search_full diverged");
    assert_eq!(ids(&full), ids(&_debug_resp), "search_full and search_debug diverged");
    assert_eq!(fetch_debug.intent, debug.intent, "fetch and debug intent plans diverged");
    assert_eq!(fetch_debug.intent_weights, debug.intent_weights, "fetch and debug intent weights diverged");
    assert!(debug.intent_weights.semantic_used, "real embedder path must audit semantic intent evidence");
}



#[test]
fn semantic_margins_activate_when_structure_is_ambiguous() {
    if !configure_local_models() {
        return;
    }
    for (query, expected) in [
        ("What meal followed my workout?", ganesh_core::search::plan::QueryIntent::Temporal),
        ("Do you think opera would appeal to her?", ganesh_core::search::plan::QueryIntent::PreferenceInference),
        ("Where is he based lately?", ganesh_core::search::plan::QueryIntent::CurrentState),
        ("Could she develop a taste for jazz?", ganesh_core::search::plan::QueryIntent::PreferenceInference),
    ] {
        assert_eq!(
            ganesh_core::search::plan::plan_query(query, 10).intent,
            ganesh_core::search::plan::QueryIntent::Single,
            "probe query must be structurally ambiguous: {query}"
        );
        let qvec = ganesh_core::embed::embed_query(query);
        let plan = ganesh_core::search::plan::plan_query_with_embedding(query, 10, qvec.as_deref());
        assert_eq!(plan.intent, expected, "semantic intent mismatch for {query}: {:?}", plan.intent_weights);
        assert!(plan.intent_weights.semantic_used, "semantic probe must use dense evidence for {query}");
    }
}
