use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget as _};
use betterlite_logging::fields::timestamps::Moment;
use betterlite_models::billed_tokens::BilledTokenRates;
use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;

use super::super::breakdown::{CalculatedCost, Capture};
use super::super::identity::{unbilled, unbilled_call};
use super::super::{CostCalculation, CostRequest, PortFailure, RecordInput, RecordResponse};
use super::support::{
    Fakes, INIT, MANAGEMENT, decimal, json_text, object_fields, record, run, state, stored_failure,
};
use crate::cost::prepare::ResponseView;
use crate::cost::usage::{BillingUsage, ResponseKind};

struct Inspect<'answer>(&'answer Json);

#[async_trait::async_trait]
impl CostCalculation for Inspect<'_> {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        assert_eq!(request.body, Some(self.0));
        assert_eq!(request.model, "alias");
        assert_eq!(request.logging.model, Some("gpt-4o"));
        assert_eq!(
            request.logging.params.unwrap().get("data_residency"),
            Some(&Json::Text("eu".to_owned()))
        );
        let clock = request.logging.timing.as_ref().unwrap();
        assert_eq!(
            clock.start_time,
            Some(&Moment::DateTime(state(INIT).start_time))
        );
        assert_eq!(
            clock.end_time,
            Some(&Moment::DateTime("2026-01-01T00:01:00Z".parse().unwrap()))
        );
        let ResponseView::Typed(view) = request.response else {
            panic!("expected typed answer")
        };
        assert_eq!(view.kind, ResponseKind::Embedding);
        assert_eq!(view.model, Some("served"));
        assert_eq!(view.service_tier, Some("priority"));
        assert_eq!(
            view.hidden_params.unwrap().get("model_id"),
            Some(&Json::Text("deployment".to_owned()))
        );
        assert_eq!(request.router_model_id, Some("deployment"));
        let BillingUsage::Mapping(usage) = &view.usage else {
            panic!("expected usage")
        };
        assert_eq!(usage.get("prompt_tokens"), Some(&json_text("12")));
        let mut capture = Capture::default();
        capture.set_cost_breakdown(&breakdown_input())?;
        Ok(CalculatedCost {
            amount: decimal("3"),
            breakdown: capture.breakdown,
        })
    }
}

fn breakdown_input() -> CostBreakdownInput {
    let rates = BilledTokenRates {
        input_cost_per_token: decimal("0.12"),
        output_cost_per_token: decimal("0.13"),
        cache_read_input_token_cost: Decimal::ZERO,
        audio_read: Decimal::ZERO,
        cache_write: Decimal::ZERO,
        cache_write_1h: Decimal::ZERO,
        reasoning: Decimal::ZERO,
    };
    CostBreakdownInput {
        input_cost: Decimal::ONE,
        output_cost: decimal("2"),
        total_cost: decimal("3"),
        tool_usage_cost: Decimal::ZERO,
        additional_costs: None,
        original_cost: None,
        discount_percent: None,
        discount_amount: None,
        margin_percent: None,
        margin_fixed_amount: None,
        margin_total_amount: None,
        cache_read_cost: None,
        cache_creation_cost: None,
        reasoning_cost: None,
        service_tier: Some("priority".to_owned()),
        data_residency: Some("eu".to_owned()),
        vertex_location: None,
        billed_token_rates: Some(rates),
    }
}

#[test]
fn answer_body_and_breakdown() {
    let fakes = Fakes::default();
    let mut log = state(INIT);
    "embedding".clone_into(&mut log.call_type);
    log.litellm_params = object_fields(r#"{"data_residency":"eu"}"#);
    log.model_call_details =
        object_fields(r#"{"end_time":"2026-01-01T00:01:00Z","additional_response_cost":1}"#);
    let body = json_text(
        r#"{"model":"served","service_tier":"priority","usage":{"prompt_tokens":12},"_hidden_params":{"model_id":"deployment","response_cost":null}}"#,
    );
    let calculator = Inspect(&body);
    let mut recorder = fakes.recorder();
    recorder.calculator = &calculator;
    let input = RecordInput {
        response: RecordResponse::Body {
            kind: ResponseKind::Embedding,
            body: &body,
        },
        cache_hit: None,
        litellm_model_name: Some("alias"),
        router_model_id: None,
    };
    assert_eq!(run(recorder.record(&mut log, input)), Some(decimal("4")));
    let stored = log.cost_breakdown.unwrap();
    assert_eq!(stored.input_cost, Some(Decimal::ONE));
    assert_eq!(stored.output_cost, Some(decimal("2")));
    assert_eq!(stored.total_cost, Some(decimal("3")));
    assert_eq!(stored.service_tier.as_deref(), Some("priority"));
    assert_eq!(stored.data_residency.as_deref(), Some("eu"));
    assert_eq!(log.billed_token_rates, breakdown_input().billed_token_rates);
}

#[test]
fn answer_failure_stores_no_cost() {
    let fakes = Fakes::default().with_failure();
    let mut log = state(INIT);
    let response = RecordResponse::Body {
        kind: ResponseKind::Chat,
        body: &json_text("{}"),
    };
    assert_eq!(record(&fakes.recorder(), &mut log, response), None);
    assert!(log.cost_breakdown.is_none());
    assert!(log.billed_token_rates.is_none());
    assert!(stored_failure(&log).is_some());
}

#[test]
fn answer_speech_hidden_cost() {
    let mut log = state(INIT);
    "speech".clone_into(&mut log.call_type);
    let fakes = Fakes::default().with_failure();
    let response = RecordResponse::Body {
        kind: ResponseKind::Speech,
        body: &json_text(r#"{"_hidden_params":{"response_cost":0.45}}"#),
    };
    assert_eq!(
        record(&fakes.recorder(), &mut log, response),
        Some(decimal("0.45"))
    );
    assert!(fakes.observe().is_empty());
    assert!(log.cost_breakdown.is_none());
}

struct Speech;

#[async_trait::async_trait]
impl CostCalculation for Speech {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        assert!(matches!(request.response, ResponseView::Other));
        assert_eq!(request.router_model_id, Some("tts"));
        assert_eq!(request.prompt, "say this");
        assert!(request.body.is_some());
        Ok(CalculatedCost {
            amount: Decimal::ONE,
            breakdown: None,
        })
    }
}

#[test]
fn answer_speech_ignores_header() {
    let mut log = state(INIT);
    "aspeech".clone_into(&mut log.call_type);
    log.model_call_details
        .insert("input".to_owned(), Json::Text("say this".to_owned()));
    let fakes = Fakes::default();
    let mut recorder = fakes.recorder();
    recorder.calculator = &Speech;
    let response = RecordResponse::Body {
        kind: ResponseKind::Speech,
        body: &json_text(
            r#"{"usage":"binary","_hidden_params":{"response_cost":null,"model_id":"tts","additional_headers":{"llm_provider-x-litellm-response-cost":"9"}}}"#,
        ),
    };
    assert_eq!(record(&recorder, &mut log, response), Some(Decimal::ONE));
    assert!(log.cost_breakdown.is_none());
}

#[rstest]
#[case::ordinary("{}", false, Decimal::ZERO)]
#[case::background("{}", true, Decimal::ONE)]
#[case::poll(
    r#"{"metadata":{"internal_call_origin":"background_response_cost_poll"}}"#,
    false,
    Decimal::ONE
)]
#[case::alternate(
    r#"{"litellm_metadata":{"internal_call_origin":"background_response_cost_poll"}}"#,
    false,
    Decimal::ONE
)]
fn answer_retrieval_billing(
    #[case] params: &str,
    #[case] background: bool,
    #[case] expected: Decimal,
) {
    let free = expected.is_zero();
    let mut log = state(MANAGEMENT);
    log.litellm_params = object_fields(params);
    assert_eq!(unbilled(&log, background), free);
    assert_eq!(
        unbilled_call(&log.call_type, &log.litellm_params, background),
        free
    );
    let fakes = Fakes::default().with_cost(Decimal::ONE);
    let body = json_text(&format!(r#"{{"background":{background}}}"#));
    let response = RecordResponse::Body {
        kind: ResponseKind::Responses,
        body: &body,
    };
    assert_eq!(
        record(&fakes.recorder(), &mut log, response),
        Some(expected)
    );
    assert_eq!(fakes.observe().is_empty(), free);
}
