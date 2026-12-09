#![cfg(test)]

use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use super::support::{
    Fixture, call_details, chat_response, event, first_message_text, job, loaded, log_success,
    number, payload, request_metadata, success_call,
};

fn keyed() -> Fixture {
    let fixture = Fixture::new();
    fixture
        .jobs
        .set(loaded(("key", "key-hash"), vec![job("job-1", &["a"])]));
    fixture
}

fn with_decision(fields: Vec<(&str, Json)>) -> IndexMap<String, Json> {
    let mut decision = IndexMap::new();
    for (name, value) in fields {
        decision.insert(name.to_owned(), value);
    }
    let mut metadata = request_metadata();
    metadata.insert("routing_decision".to_owned(), Json::Object(decision));
    metadata
}

fn classifier_cost() -> Json {
    Json::Number(Number::from_f64(0.003_f64).unwrap())
}

#[tokio::test]
async fn the_control_values_reach_the_pipeline() {
    let fixture = keyed();
    let request = with_decision(vec![
        ("tier_label", Json::Text("premium".to_owned())),
        ("classifier_cost", classifier_cost()),
    ]);
    let mut result = payload();
    result.cache_hit = Some(true);
    result.model_parameters = IndexMap::from([
        ("max_tokens".to_owned(), Json::Number(number(64))),
        ("temperature".to_owned(), Json::Null),
        ("tools".to_owned(), Json::List(Vec::new())),
    ]);
    log_success(&fixture, result, request.clone()).await;
    fixture.finish().await;
    let calls = fixture.evaluation.calls();
    let call = &calls[0];
    assert_eq!(call.real_cost, Decimal::new(25, 2));
    assert_eq!(call.real_classifier_cost, Decimal::new(3, 3));
    assert!(call.real_cache_hit);
    assert_eq!(call.real_model, "gpt-4o");
    assert_eq!(call.control_tier.as_deref(), Some("premium"));
    assert_eq!(call.request_id, "chatcmpl-1");
    assert_eq!(call.parent_metadata, request);
    assert_eq!(
        call.shadow_params.get("max_tokens"),
        Some(&Json::Number(number(64)))
    );
    assert!(call.shadow_params.get("temperature").is_none());
    assert!(call.shadow_params.get("tools").is_none());
    assert_eq!(first_message_text(&call.messages), "what is 2+2?");
}

#[rstest]
#[case::an_explicit_true(Some(true), true)]
#[case::an_explicit_false(Some(false), false)]
#[case::no_cache_hit(None, false)]
#[tokio::test]
async fn only_an_explicit_true_cache_hit_reaches_the_pipeline(
    #[case] cache_hit: Option<bool>,
    #[case] forwarded: bool,
) {
    let fixture = keyed();
    let mut result = payload();
    result.cache_hit = cache_hit;
    log_success(&fixture, result, request_metadata()).await;
    fixture.finish().await;
    assert_eq!(fixture.evaluation.calls()[0].real_cache_hit, forwarded);
}

#[rstest]
#[case::the_label(Some("premium"), Some("standard"), Some("premium"))]
#[case::an_empty_label_falls_back(Some(""), Some("standard"), Some("standard"))]
#[case::a_tier_alone(None, Some("standard"), Some("standard"))]
#[case::neither(None, None, None)]
#[tokio::test]
async fn the_control_tier_reads_the_label_then_the_tier(
    #[case] label: Option<&str>,
    #[case] tier: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let fixture = keyed();
    let mut fields = Vec::new();
    if let Some(label_text) = label {
        fields.push(("tier_label", Json::Text(label_text.to_owned())));
    }
    if let Some(tier_text) = tier {
        fields.push(("tier", Json::Text(tier_text.to_owned())));
    }
    log_success(&fixture, payload(), with_decision(fields)).await;
    fixture.finish().await;
    assert_eq!(
        fixture.evaluation.calls()[0].control_tier.as_deref(),
        expected
    );
}

#[rstest]
#[case::a_text_cost(Some(Json::Text("0.5".to_owned())))]
#[case::a_null_cost(Some(Json::Null))]
#[case::no_cost(None)]
#[tokio::test]
async fn a_non_numeric_classifier_cost_reads_as_zero(#[case] cost: Option<Json>) {
    let fixture = keyed();
    let mut fields = Vec::new();
    if let Some(cost_value) = cost {
        fields.push(("classifier_cost", cost_value));
    }
    log_success(&fixture, payload(), with_decision(fields)).await;
    fixture.finish().await;
    assert_eq!(
        fixture.evaluation.calls()[0].real_classifier_cost,
        Decimal::ZERO
    );
}

#[tokio::test]
async fn an_unjudgeable_sample_is_counted_per_eligible_job() {
    let fixture = Fixture::new();
    fixture.jobs.set(loaded(
        ("key", "key-hash"),
        vec![job("first", &["a"]), job("second", &["a"])],
    ));
    fixture
        .run(
            event(payload()),
            success_call(call_details(request_metadata()), chat_response("")),
        )
        .await;
    fixture.finish().await;
    assert_eq!(
        fixture.funnel.events(),
        vec![
            ("first".to_owned(), FunnelStage::Unjudgeable),
            ("second".to_owned(), FunnelStage::Unjudgeable),
        ]
    );
    assert!(fixture.evaluation.calls().is_empty());
    let state = fixture.logger.admission.lock().unwrap();
    assert_eq!(state.in_flight, 0);
    assert!(state.job_starts.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(state);
}
