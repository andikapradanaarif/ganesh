use crate::mode2::{invoke_judge, invoke_reader, full_context_payload, reader_payload_with_facts, JudgeOutcome, Mode2QuestionInput, Mode2QuestionOutcome, Mode2Runtime, ProviderAccounting};
use serde_json::Value;

pub(crate) fn evaluate_full_context(
    runtime: &Mode2Runtime,
    input: Mode2QuestionInput<'_>,
    transcript: &str,
    truncated: bool,
    acct: &mut ProviderAccounting,
) -> Mode2QuestionOutcome {
    let payload = full_context_payload(input.question, input.as_of, transcript, truncated);
    let reader = invoke_reader(runtime, &payload, acct);
    let judge = if let Some(err) = &reader.error {
        JudgeOutcome { correct: false, verdict: "UNSCORED".into(), reason: format!("reader instrumentation error: {err}"), error: None }
    } else {
        invoke_judge(runtime, input.question, input.gold_answer, &reader.answer, input.is_adversarial, input.category, acct)
    };
    Mode2QuestionOutcome {
        answer: reader.answer,
        abstained: reader.abstained,
        correct: judge.correct,
        verdict: judge.verdict,
        judge_reason: judge.reason,
        reader_error: reader.error,
        judge_error: judge.error,
    }
}


pub(crate) fn evaluate_question_dual(
    runtime: &Mode2Runtime,
    input: Mode2QuestionInput<'_>,
    response: &Value,
    brief: &Value,
    facts_response: Option<&Value>,
    acct: &mut ProviderAccounting,
) -> Mode2QuestionOutcome {
    let payload = reader_payload_with_facts(input.question, input.as_of, response, brief, facts_response);
    let reader = invoke_reader(runtime, &payload, acct);
    let judge = if let Some(err) = &reader.error {
        JudgeOutcome { correct: false, verdict: "UNSCORED".into(), reason: format!("reader instrumentation error: {err}"), error: None }
    } else {
        invoke_judge(runtime, input.question, input.gold_answer, &reader.answer, input.is_adversarial, input.category, acct)
    };
    Mode2QuestionOutcome {
        answer: reader.answer,
        abstained: reader.abstained,
        correct: judge.correct,
        verdict: judge.verdict,
        judge_reason: judge.reason,
        reader_error: reader.error,
        judge_error: judge.error,
    }
}

