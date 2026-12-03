#![allow(unused_imports)]
//
//! Compile-time guard pinning the crate-API surface to the pre-refactor baseline.
//!
//! Every item below was `pub` in the pre-split god files (store.rs, search.rs,
//! accept.rs, tier2.rs at 5efe39a). If a future refactor reduces any item's
//! visibility, this test target fails to compile — making API-surface drift a
//! build error rather than a review finding.
//!
//! Deliberate exceptions, decided in PR #224 review:
//!   - count_source_revisions, current_successor, insert_audit, revision_project:
//!     verified-dead functions removed in round 3 (zero callers workspace-wide).
//!   - import_rows_tx: deliberately crate-private (round-3 finding 2) — it exposes
//!     a raw rusqlite::Connection and must never re-enter the public surface.
//!   - QaModel: renamed to LocalQaVerifier (acknowledged break, owner decision pending).
//!   - AccessCtx: dead API surface removed in #226 — never constructed anywhere,
//!     existed only because this probe pinned it.
use ganesh_core::store::EligibilityAnalysis as _;
use ganesh_core::store::ImportOutcome as _;
use ganesh_core::store::OwnerRevisionRow as _;
use ganesh_core::store::RevisionMeta as _;
use ganesh_core::store::Store as _;
use ganesh_core::store::StoreError as _;
use ganesh_core::store::all_revision_meta as _;
use ganesh_core::store::chain_ancestors as _;
use ganesh_core::store::chain_heads as _;
use ganesh_core::store::delete_revision as _;
use ganesh_core::store::delete_source as _;
use ganesh_core::store::distinct_scopes as _;
use ganesh_core::store::eligibility_analysis as _;
use ganesh_core::store::eligible_revisions as _;
use ganesh_core::store::is_tier2 as _;
use ganesh_core::store::list_revisions as _;
use ganesh_core::store::permitted as _;
use ganesh_core::store::revision_exists as _;
use ganesh_core::store::revision_passages as _;
use ganesh_core::store::revision_status as _;
use ganesh_core::store::revision_timeline as _;
use ganesh_core::store::revoke as _;
use ganesh_core::store::revoke_with_actor as _;
use ganesh_core::store::source_deletion_authority as _;
use ganesh_core::store::tier2_meta_row as _;
use ganesh_core::store::visible_to as _;
use ganesh_core::store::withdraw_revision as _;
use ganesh_core::search::CandidateRow as _;
use ganesh_core::search::CorpusView as _;
use ganesh_core::search::DatePrecision as _;
use ganesh_core::search::FRAMING_WORDS as _;
use ganesh_core::search::MEASURE_PROPS as _;
use ganesh_core::search::RetrievalConfig as _;
use ganesh_core::search::SearchDebug as _;
use ganesh_core::search::date_activation as _;
use ganesh_core::search::date_tier as _;
use ganesh_core::search::evaluate_phase as _;
use ganesh_core::search::evaluate_view as _;
use ganesh_core::search::fetch_phase as _;
use ganesh_core::search::framing_stems as _;
use ganesh_core::search::normalize_checkboxes as _;
use ganesh_core::search::passage_date_score as _;
use ganesh_core::search::query_terms as _;
use ganesh_core::search::rendered_context_text as _;
use ganesh_core::search::salient_entities as _;
use ganesh_core::search::search as _;
use ganesh_core::search::search_debug as _;
use ganesh_core::search::search_full as _;
use ganesh_core::search::sentence_date_score as _;
use ganesh_core::search::stemmed_index_text as _;
use ganesh_core::search::stemmed_index_text_meta as _;
use ganesh_core::search::stemmed_tokens as _;
use ganesh_core::accept::ATTEMPT_CUES as _;
use ganesh_core::accept::AcceptanceTrace as _;
use ganesh_core::accept::DecideInput as _;
use ganesh_core::accept::FUTURE_CUES as _;
use ganesh_core::accept::PROPOSE_CUES as _;
use ganesh_core::accept::QuantityMention as _;
use ganesh_core::accept::StateSpan as _;
use ganesh_core::accept::TRANSITION_CUES as _;
use ganesh_core::accept::VERIFY_CUES as _;
use ganesh_core::accept::action_supports as _;
use ganesh_core::accept::adjacent_unit as _;
use ganesh_core::accept::canonical_unit as _;
use ganesh_core::accept::class_satisfies as _;
use ganesh_core::accept::clauses as _;
use ganesh_core::accept::code_literal_context as _;
use ganesh_core::accept::cue_class_of as _;
use ganesh_core::accept::decide as _;
use ganesh_core::accept::dehyphen as _;
use ganesh_core::accept::dialogue_speakers as _;
use ganesh_core::accept::dialogue_turns as _;
use ganesh_core::accept::entity_coverage_blocks_override as _;
use ganesh_core::accept::exact_date_query as _;
use ganesh_core::accept::future_tense_date_query as _;
use ganesh_core::accept::irregular_canon as _;
use ganesh_core::accept::measured_property_terms as _;
use ganesh_core::accept::mission_qualifiers as _;
use ganesh_core::accept::past_tense_date_query as _;
use ganesh_core::accept::pronominal_one as _;
use ganesh_core::accept::qa_extractive_question as _;
use ganesh_core::accept::quantifying_window as _;
use ganesh_core::accept::quantity_candidates as _;
use ganesh_core::accept::query_env_stems as _;
use ganesh_core::accept::question_clauses as _;
use ganesh_core::accept::question_predicate as _;
use ganesh_core::accept::question_subjects as _;
use ganesh_core::accept::requested_unit as _;
use ganesh_core::accept::sentence_is_planned as _;
use ganesh_core::accept::sentence_mentions_qualifier as _;
use ganesh_core::accept::sentences as _;
use ganesh_core::accept::span_turn as _;
use ganesh_core::accept::span_turn_speaker as _;
use ganesh_core::accept::stem_matches_eventually as _;
use ganesh_core::accept::unit_adjacent_decimal as _;
use ganesh_core::tier2::CheckpointSpec as _;
use ganesh_core::tier2::EvidenceSpec as _;
use ganesh_core::tier2::InlineEvidence as _;
use ganesh_core::tier2::LESSON_BODY_CAP as _;
use ganesh_core::tier2::LessonSpec as _;
use ganesh_core::tier2::TIER2_FIELD_CAP as _;
use ganesh_core::tier2::Tier2Error as _;
use ganesh_core::tier2::VALID_CATEGORIES as _;
use ganesh_core::tier2::VALID_STATUSES as _;
use ganesh_core::tier2::WriteReceipt as _;
use ganesh_core::tier2::render_checkpoint as _;
use ganesh_core::tier2::render_checkpoint_payload as _;
use ganesh_core::tier2::render_lesson as _;
use ganesh_core::tier2::render_lesson_payload as _;
use ganesh_core::tier2::validate_support as _;
use ganesh_core::tier2::validate_support_in_scope as _;
use ganesh_core::tier2::write_checkpoint as _;
use ganesh_core::tier2::write_evidence as _;
use ganesh_core::tier2::write_lesson as _;
