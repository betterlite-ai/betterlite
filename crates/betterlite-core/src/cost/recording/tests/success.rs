use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;

use super::super::breakdown::CalculatedCost;
use super::super::hidden::record_hidden;
use super::super::success::{record_success, success_response};
use super::super::{CostCalculation, CostRequest, PortFailure, RecordResponse};
use super::support::{
    Fakes, decimal, json_text, openai, priced_gpt4o, run, state, stored_diagnostic,
};
use crate::cost::prepare::ResponseView;
use crate::cost::usage::ResponseKind;

const HIDDEN_REPLY: &str = r#"{"model":"gpt-4o","usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15},"_hidden_params":{"response_cost":0.5}}"#;
const ZERO_REPLY: &str = r#"{"model":"gpt-4o","usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15},"_hidden_params":{"response_cost":0,"model_id":"deployment-2"}}"#;
const FINDING: &str =
    r#"{"reason":"pricing_not_applied","pricing_model":"gpt-4o","missing_pricing_keys":[]}"#;

fn log_of(call_type: &str) -> String {
    format!(
        r#"{{"model":"gpt-4o","call_type":"{call_type}","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1"}}"#
    )
}

#[rstest]
#[case::chat(SuccessResult::Chat(json_text(HIDDEN_REPLY)), "acompletion", "0.5", 0)]
#[case::embeddings(
    SuccessResult::Embeddings(json_text(HIDDEN_REPLY)),
    "aembedding",
    "0.5",
    0
)]
#[case::chunk(SuccessResult::Chunk(json_text(HIDDEN_REPLY)), "acompletion", "0.5", 0)]
#[case::other(SuccessResult::Other(json_text(HIDDEN_REPLY)), "acompletion", "2", 1)]
#[case::unknown_call_type(SuccessResult::Chat(json_text(HIDDEN_REPLY)), "not_a_call", "2", 1)]
fn success_reads_a_typed_reply_by_its_call_type_and_the_rest_as_a_mapping(
    #[case] result: SuccessResult,
    #[case] call_type: &str,
    #[case] expected: &str,
    #[case] calculations: usize,
) {
    let fakes = Fakes::default().with_cost(decimal("2"));
    let mut log = state(&log_of(call_type));
    openai(&mut log);
    let cost = run(record_success(&fakes.recorder(), &mut log, &result));
    assert_eq!(cost, Some(decimal(expected)));
    assert_eq!(fakes.observe().len(), calculations);
}

#[test]
fn a_hidden_zero_cost_records_the_zero_cost_finding() {
    let fakes = priced_gpt4o(Fakes::default());
    let mut log = state(&log_of("acompletion"));
    openai(&mut log);
    let body = json_text(ZERO_REPLY);
    let response = RecordResponse::Body {
        kind: ResponseKind::Chat,
        body: &body,
    };
    record_hidden(&fakes.recorder(), &mut log, response, Decimal::ZERO);
    assert_eq!(stored_diagnostic(&log), Some(json_text(FINDING)));
    assert!(log.cost.zero_cost_warned);
    assert!(fakes.observe().is_empty());
}

#[test]
fn a_hidden_cost_above_zero_stores_no_finding() {
    let fakes = priced_gpt4o(Fakes::default());
    let mut log = state(&log_of("acompletion"));
    openai(&mut log);
    let body = json_text(HIDDEN_REPLY);
    let response = RecordResponse::Json(&body);
    record_hidden(&fakes.recorder(), &mut log, response, decimal("0.5"));
    assert_eq!(stored_diagnostic(&log), Some(Json::Null));
    assert!(!log.cost.zero_cost_warned);
}

#[test]
fn a_hidden_cost_on_an_unreadable_answer_skips_the_diagnostic() {
    let fakes = priced_gpt4o(Fakes::default());
    let mut log = state(&log_of("acompletion"));
    openai(&mut log);
    let body = json_text("[]");
    let response = RecordResponse::Body {
        kind: ResponseKind::Chat,
        body: &body,
    };
    record_hidden(&fakes.recorder(), &mut log, response, Decimal::ZERO);
    assert_eq!(stored_diagnostic(&log), None);
}

#[test]
fn a_hidden_cost_on_a_generate_content_body_reads_it_as_a_mapping() {
    let fakes = priced_gpt4o(Fakes::default());
    let mut log = state(&log_of("acompletion"));
    openai(&mut log);
    let body = json_text(ZERO_REPLY);
    record_hidden(
        &fakes.recorder(),
        &mut log,
        RecordResponse::GenerateContent(&body),
        Decimal::ZERO,
    );
    assert_eq!(stored_diagnostic(&log), Some(json_text(FINDING)));
}

const IMAGE_REPLY: &str = r#"{"created":1,"data":[{"url":"https://images.example/1.png"}]}"#;

// the image branch is the one a typed answer logged with aimage_generation reaches; it prices the answer above zero
struct ImagePriced;

#[async_trait::async_trait]
impl CostCalculation for ImagePriced {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        let ResponseView::Typed(view) = request.response else {
            panic!("a typed answer reaches the calculator as a typed view")
        };
        assert_eq!(view.kind, ResponseKind::Image);
        Ok(CalculatedCost {
            amount: decimal("0.04"),
            breakdown: None,
        })
    }
}

#[rstest]
#[case::typed(SuccessResult::Typed(json_text(IMAGE_REPLY)), true)]
#[case::other(SuccessResult::Other(json_text(IMAGE_REPLY)), false)]
fn typed_answer_reads_by_the_log_call_type_and_other_as_a_mapping(
    #[case] result: SuccessResult,
    #[case] image: bool,
) {
    let response = success_response("aimage_generation", &result);
    assert_eq!(
        matches!(
            response,
            RecordResponse::Body {
                kind: ResponseKind::Image,
                ..
            }
        ),
        image
    );
    assert_eq!(matches!(response, RecordResponse::Json(_)), !image);
}

#[test]
fn typed_image_answer_is_priced_by_the_image_branch() {
    let fakes = Fakes::default();
    let mut recorder = fakes.recorder();
    recorder.calculator = &ImagePriced;
    let mut log = state(&log_of("aimage_generation"));
    openai(&mut log);
    let result = SuccessResult::Typed(json_text(IMAGE_REPLY));
    let cost = run(record_success(&recorder, &mut log, &result));
    assert_eq!(cost, Some(decimal("0.04")));
}

#[test]
fn typed_answer_takes_its_hidden_cost_as_chat_does() {
    let fakes = Fakes::default().with_cost(decimal("2"));
    let mut log = state(&log_of("acompletion"));
    openai(&mut log);
    let result = SuccessResult::Typed(json_text(HIDDEN_REPLY));
    let cost = run(record_success(&fakes.recorder(), &mut log, &result));
    assert_eq!(cost, Some(decimal("0.5")));
    assert!(fakes.observe().is_empty());
}
