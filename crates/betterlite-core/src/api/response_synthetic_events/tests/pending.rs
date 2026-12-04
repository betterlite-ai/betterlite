#![cfg(test)]

use futures_util::FutureExt as _;
use rstest::rstest;

use super::*;

#[tokio::test]
async fn estimate_waits_for_the_tokenizer() {
    let tokenization = FixedTokenization::working();
    let request_input = json(r#""hello""#);
    let responses_api_request = json("{}");
    let request = EstimateRequest {
        model: "gpt-4o",
        request_input: &request_input,
        responses_api_request: &responses_api_request,
        generated_text: "generated",
    };
    assert!(
        estimate_usage_from_text(&tokenization, &request)
            .now_or_never()
            .is_none(),
        "the tokenizer is still pending after one poll"
    );
    let estimated = estimate_usage_from_text(&tokenization, &request)
        .await
        .expect("the estimate answers");
    assert_eq!(estimated.input_tokens, 3);
    assert_eq!(estimated.output_tokens, 4);
    assert_eq!(estimated.total_tokens, 7);
}

#[tokio::test]
async fn typed_stamp_waits_for_the_calculator() {
    let calculator = FixedCost::returning(Decimal::new(25, 2));
    let mut transformed = response_with(
        "[]",
        r#","usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}"#,
    );
    assert!(
        stamp_usage_cost(&mut transformed, Some(&calculator))
            .now_or_never()
            .is_none(),
        "the calculator is still pending after one poll"
    );
    stamp_usage_cost(&mut transformed, Some(&calculator)).await;
    assert_eq!(
        transformed.usage.as_ref().unwrap().cost,
        Some(Decimal::new(25, 2))
    );
}

#[tokio::test]
async fn object_stamp_waits_for_the_calculator() {
    let calculator = FixedCost::returning(Decimal::new(25, 2));
    let mut object =
        json(r#"{"id":"resp_a","usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}}"#);
    let Json::Object(fields) = &mut object else {
        panic!("the fixture is an object");
    };
    assert!(
        stamp_object_usage_cost(fields, Some(&calculator))
            .now_or_never()
            .is_none(),
        "the calculator is still pending after one poll"
    );
    stamp_object_usage_cost(fields, Some(&calculator)).await;
    assert_eq!(number_text(at(&object, &["usage", "cost"])), "0.25");
}

#[tokio::test]
async fn billed_terminal_waits_for_the_estimate() {
    let estimate = FixedEstimate::returning(3, 4);
    let response = response("[]");
    assert!(
        billed_terminal_response(&response, Some(&estimate))
            .now_or_never()
            .is_none(),
        "the estimate is still pending after one poll"
    );
    let BilledTerminal::Estimated(copied) =
        billed_terminal_response(&response, Some(&estimate)).await
    else {
        panic!("absent usage with an estimator makes a copy");
    };
    let copied_usage = copied.usage.as_ref().expect("the estimate fills usage");
    assert_eq!(copied_usage.input_tokens, 3);
    assert_eq!(copied_usage.output_tokens, 4);
    assert_eq!(copied_usage.total_tokens, 7);
    let object = json(r#"{"id":"resp_a","created_at":2,"output":[]}"#);
    assert!(
        billed_terminal_object(&object, Some(&estimate))
            .now_or_never()
            .is_none(),
        "the estimate is still pending after one poll"
    );
    let built = billed_terminal_object(&object, Some(&estimate))
        .await
        .expect("an object response is billed");
    let object_usage = built.get("usage").expect("the estimate fills usage");
    assert_eq!(integer(at(object_usage, &["input_tokens"])), 3);
    assert_eq!(integer(at(object_usage, &["output_tokens"])), 4);
    assert_eq!(integer(at(object_usage, &["total_tokens"])), 7);
}

#[rstest]
#[case::created("response.created")]
#[case::in_progress("response.in_progress")]
#[case::completed("response.completed")]
#[tokio::test]
async fn synthetic_events_wait_for_the_calculator(#[case] event_kind: &str) {
    let calculator = FixedCost::returning(Decimal::new(25, 2));
    let output = format!("[{}]", message_with_text("msg_a", "hi"));
    let mut transformed = response_with(
        &output,
        r#","usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7}"#,
    );
    assert!(
        build_synthetic_response_events(&mut transformed, Some(&calculator), 5)
            .now_or_never()
            .is_none(),
        "the calculator is still pending after one poll"
    );
    let built = build_synthetic_response_events(&mut transformed, Some(&calculator), 5)
        .await
        .unwrap();
    let events = events_json(&built);
    assert_eq!(
        number_text(at(
            event_of(&events, event_kind),
            &["response", "usage", "cost"]
        )),
        "0.25",
        "{event_kind} carries the stamped cost"
    );
}
