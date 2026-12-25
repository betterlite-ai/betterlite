use std::sync::{Mutex, PoisonError};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;

use super::super::answer_parts::AnswerParts;
use super::super::breakdown::{CalculatedCost, Capture};
use super::super::success::record_success;
use super::super::{CostCalculation, CostRequest, PortFailure};
use super::support::{Fakes, decimal, json_text, openai, run, state, stored_failure};
use crate::cost::completion::tests::rig::{Rig, rig};
use crate::cost::prepare::ResponseView;

// gpt-4o-realtime-preview's text rates, and the cheaper rates of the model a session reports.
const PREVIEW: &[(&str, &str)] = &[
    ("input_cost_per_token", "0.000005"),
    ("output_cost_per_token", "0.00002"),
];
const MINI: &[(&str, &str)] = &[
    ("input_cost_per_token", "0.0000006"),
    ("output_cost_per_token", "0.0000024"),
];
const FIRST_DONE: &str = r#"{"type":"response.done","response":{"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}"#;
const SECOND_DONE: &str = r#"{"type":"response.done","response":{"usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}"#;
const MINI_CREATED: &str =
    r#"{"type":"session.created","session":{"model":"gpt-4o-mini-realtime-preview"}}"#;
const PRIORITY_DONE: &str = r#"{"type":"response.completed","response":{"service_tier":"priority","usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}"#;
const PRIORITY_AGAIN: &str = r#"{"type":"response.completed","response":{"service_tier":"priority","usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}"#;
const DEFAULT_DONE: &str = r#"{"type":"response.completed","response":{"service_tier":"default","usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}"#;

// The shape the calculator was handed: a session with its tier, summed usage and events, or a plain mapping.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Session {
        service_tier: Option<String>,
        prompt_tokens: i64,
        completion_tokens: i64,
        events: usize,
    },
    Mapping,
}

// completion_cost over the rig's prices, read the way the production ports read it, after noting the view it got.
struct Priced {
    rig: Rig,
    seen: Mutex<Vec<Seen>>,
}

#[async_trait::async_trait]
impl CostCalculation for Priced {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        let seen = match request.response {
            ResponseView::Realtime { record, usage } => Seen::Session {
                service_tier: record.service_tier.clone(),
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                events: record.results.len(),
            },
            ResponseView::Typed(_) | ResponseView::Dictionary(_) | ResponseView::Other => {
                Seen::Mapping
            }
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
        let parts = AnswerParts::read(request)?;
        let args = parts.completion_args(request);
        let mut captured = Capture::default();
        let amount = self.rig.charge(&args, Some(&mut captured)).await?;
        Ok(CalculatedCost {
            amount,
            breakdown: captured.breakdown,
        })
    }
}

fn session_log(call_type: &str) -> LoggingState {
    let mut log = state(&format!(
        r#"{{"model":"gpt-4o-realtime-preview","call_type":"{call_type}","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1"}}"#
    ));
    openai(&mut log);
    log
}

fn transcript(events: &[&str]) -> SuccessResult {
    SuccessResult::Other(Json::List(events.iter().copied().map(json_text).collect()))
}

// One success record under the call type at the rig's prices: the cost and every view the calculator got.
fn recorded(
    call_type: &str,
    result: &SuccessResult,
    prices: &[(&str, &[(&str, &str)])],
) -> (Option<Decimal>, Vec<Seen>) {
    let fakes = Fakes::default();
    let calculator = Priced {
        rig: rig(prices),
        seen: Mutex::default(),
    };
    let mut recorder = fakes.recorder();
    recorder.calculator = &calculator;
    let mut log = session_log(call_type);
    let cost = run(record_success(&recorder, &mut log, result));
    let seen = calculator
        .seen
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    (cost, seen)
}

#[test]
fn realtime_success_prices_the_summed_response_done_usage_at_the_call_model() {
    let result = transcript(&[FIRST_DONE, SECOND_DONE]);
    // the stage prices the provider-prefixed call model, and the rig's catalog matches exact keys only
    let (cost, _seen) = recorded(
        "_arealtime",
        &result,
        &[("openai/gpt-4o-realtime-preview", PREVIEW)],
    );
    // 30 prompt tokens at 0.000005 and 15 completion tokens at 0.00002.
    assert_eq!(cost, Some(decimal("0.00045")));
}

#[test]
fn realtime_success_prices_at_the_model_session_created_names() {
    let result = transcript(&[MINI_CREATED, FIRST_DONE]);
    let (cost, _seen) = recorded(
        "_arealtime",
        &result,
        &[
            ("gpt-4o-realtime-preview", PREVIEW),
            ("gpt-4o-mini-realtime-preview", MINI),
        ],
    );
    // 10 prompt tokens at 0.0000006 and 5 completion tokens at 0.0000024.
    assert_eq!(cost, Some(decimal("0.000018")));
}

#[rstest]
#[case::one_tier(&[PRIORITY_DONE, PRIORITY_AGAIN], Some("priority"))]
#[case::two_tiers(&[PRIORITY_DONE, DEFAULT_DONE], None)]
fn realtime_success_records_the_websocket_tier_its_events_share(
    #[case] events: &[&str],
    #[case] service_tier: Option<&str>,
) {
    let (_cost, seen) = recorded("_aresponses_websocket", &transcript(events), &[]);
    assert_eq!(
        seen,
        vec![Seen::Session {
            service_tier: service_tier.map(str::to_owned),
            prompt_tokens: 30,
            completion_tokens: 15,
            events: 2,
        }]
    );
}

#[test]
fn realtime_success_sums_a_realtime_session_without_a_tier() {
    let result = transcript(&[MINI_CREATED, FIRST_DONE, SECOND_DONE]);
    let (_cost, seen) = recorded("_arealtime", &result, &[]);
    assert_eq!(
        seen,
        vec![Seen::Session {
            service_tier: None,
            prompt_tokens: 30,
            completion_tokens: 15,
            events: 3,
        }]
    );
}

#[rstest]
#[case::another_call_type("acompletion", transcript(&[FIRST_DONE, SECOND_DONE]))]
#[case::not_a_list("_arealtime", SuccessResult::Other(json_text(FIRST_DONE)))]
fn realtime_success_keeps_a_json_record_outside_a_session_list(
    #[case] call_type: &str,
    #[case] result: SuccessResult,
) {
    let (_cost, seen) = recorded(call_type, &result, &[]);
    assert_eq!(seen, vec![Seen::Mapping]);
}

#[test]
fn realtime_success_without_an_event_type_records_a_preparation_failure() {
    let fakes = Fakes::default();
    let calculator = Priced {
        rig: rig(&[]),
        seen: Mutex::default(),
    };
    let mut recorder = fakes.recorder();
    recorder.calculator = &calculator;
    let mut log = session_log("_arealtime");
    let result = transcript(&[r#"{"response":{}}"#]);
    assert_eq!(run(record_success(&recorder, &mut log, &result)), None);
    assert!(stored_failure(&log).is_some());
    assert!(calculator.seen.into_inner().unwrap().is_empty());
}
