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
use mem_core::store::EligibilityAnalysis as _;
use mem_core::store::ImportOutcome as _;
use mem_core::store::OwnerRevisionRow as _;
use mem_core::store::RevisionMeta as _;
use mem_core::store::Store as _;
use mem_core::store::StoreError as _;
use mem_core::store::all_revision_meta as _;
use mem_core::store::chain_ancestors as _;
use mem_core::store::chain_heads as _;
use mem_core::store::delete_revision as _;
use mem_core::store::delete_source as _;
use mem_core::store::distinct_scopes as _;
use mem_core::store::eligibility_analysis as _;
use mem_core::store::eligible_revisions as _;
use mem_core::store::is_tier2 as _;
use mem_core::store::list_revisions as _;
use mem_core::store::permitted as _;
use mem_core::store::revision_exists as _;
use mem_core::store::revision_passages as _;
use mem_core::store::revision_status as _;
use mem_core::store::revision_timeline as _;
use mem_core::store::revoke as _;
use mem_core::store::revoke_with_actor as _;
use mem_core::store::source_deletion_authority as _;
use mem_core::store::tier2_meta_row as _;
use mem_core::store::visible_to as _;
use mem_core::store::withdraw_revision as _;
use mem_core::search::CandidateRow as _;
use mem_core::search::CorpusView as _;
use mem_core::search::DatePrecision as _;
use mem_core::search::FRAMING_WORDS as _;
use mem_core::search::MEASURE_PROPS as _;
use mem_core::search::RetrievalConfig as _;
use mem_core::search::SearchDebug as _;
use mem_core::search::date_activation as _;
use mem_core::search::date_tier as _;
use mem_core::search::evaluate_phase as _;
use mem_core::search::evaluate_view as _;
use mem_core::search::fetch_phase as _;
use mem_core::search::framing_stems as _;
use mem_core::search::normalize_checkboxes as _;
use mem_core::search::passage_date_score as _;
use mem_core::search::query_terms as _;
use mem_core::search::rendered_context_text as _;
use mem_core::search::salient_entities as _;
use mem_core::search::search as _;
use mem_core::search::search_debug as _;
use mem_core::search::search_full as _;
use mem_core::search::sentence_date_score as _;
use mem_core::search::stemmed_index_text as _;
use mem_core::search::stemmed_index_text_meta as _;
use mem_core::search::stemmed_tokens as _;
use mem_core::accept::ATTEMPT_CUES as _;
use mem_core::accept::AcceptanceTrace as _;
use mem_core::accept::DecideInput as _;
use mem_core::accept::FUTURE_CUES as _;
use mem_core::accept::PROPOSE_CUES as _;
use mem_core::accept::QuantityMention as _;
use mem_core::accept::StateSpan as _;
use mem_core::accept::TRANSITION_CUES as _;
use mem_core::accept::VERIFY_CUES as _;
use mem_core::accept::action_supports as _;
use mem_core::accept::adjacent_unit as _;
use mem_core::accept::canonical_unit as _;
use mem_core::accept::class_satisfies as _;
use mem_core::accept::clauses as _;
use mem_core::accept::code_literal_context as _;
use mem_core::accept::cue_class_of as _;
use mem_core::accept::decide as _;
use mem_core::accept::dehyphen as _;
use mem_core::accept::dialogue_speakers as _;
use mem_core::accept::dialogue_turns as _;
use mem_core::accept::entity_coverage_blocks_override as _;
use mem_core::accept::exact_date_query as _;
use mem_core::accept::future_tense_date_query as _;
use mem_core::accept::irregular_canon as _;
use mem_core::accept::measured_property_terms as _;
use mem_core::accept::mission_qualifiers as _;
use mem_core::accept::past_tense_date_query as _;
use mem_core::accept::pronominal_one as _;
use mem_core::accept::qa_extractive_question as _;
use mem_core::accept::quantifying_window as _;
use mem_core::accept::quantity_candidates as _;
use mem_core::accept::query_env_stems as _;
use mem_core::accept::question_clauses as _;
use mem_core::accept::question_predicate as _;
use mem_core::accept::question_subjects as _;
use mem_core::accept::requested_unit as _;
use mem_core::accept::sentence_is_planned as _;
use mem_core::accept::sentence_mentions_qualifier as _;
use mem_core::accept::sentences as _;
use mem_core::accept::span_turn as _;
use mem_core::accept::span_turn_speaker as _;
use mem_core::accept::stem_matches_eventually as _;
use mem_core::accept::unit_adjacent_decimal as _;
use mem_core::tier2::CheckpointSpec as _;
use mem_core::tier2::EvidenceSpec as _;
use mem_core::tier2::InlineEvidence as _;
use mem_core::tier2::LESSON_BODY_CAP as _;
use mem_core::tier2::LessonSpec as _;
use mem_core::tier2::TIER2_FIELD_CAP as _;
use mem_core::tier2::Tier2Error as _;
use mem_core::tier2::VALID_CATEGORIES as _;
use mem_core::tier2::VALID_STATUSES as _;
use mem_core::tier2::WriteReceipt as _;
use mem_core::tier2::render_checkpoint as _;
use mem_core::tier2::render_checkpoint_payload as _;
use mem_core::tier2::render_lesson as _;
use mem_core::tier2::render_lesson_payload as _;
use mem_core::tier2::validate_support as _;
use mem_core::tier2::validate_support_in_scope as _;
use mem_core::tier2::write_checkpoint as _;
use mem_core::tier2::write_evidence as _;
use mem_core::tier2::write_lesson as _;
