#![cfg(test)]

pub(crate) mod support;

use std::sync::Arc;
use std::sync::PoisonError;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use betterlite_core::routes::CallType;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use rstest::rstest;

use self::support::{
    AnswerPorts, DECISIONS, Ports, SYSTEMONE, assert_header, body_json, body_text, data, get,
    harness, header_value, json, json_map, post,
};
use super::error::DecisionsRouteError;
use super::state::DecisionRoute;
use crate::custom_headers::input::{KeyHeaderView, LoggingHeaderView};

#[rstest]
#[case::v1_systemone("/v1/systemone")]
#[case::systemone("/systemone")]
#[tokio::test]
async fn route_systemone_paths_answer_post(#[case] path: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, SYSTEMONE).await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.dispatches.len(), 1);
    assert_eq!(recorded.dispatches[0].0, DecisionRoute::SystemOne);
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::v1_decisions("/v1/decisions")]
#[case::decisions("/decisions")]
#[tokio::test]
async fn route_decisions_paths_answer_post(#[case] path: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, DECISIONS).await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.dispatches.len(), 1);
    assert_eq!(recorded.dispatches[0].0, DecisionRoute::Decisions);
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::v1_systemone("/v1/systemone")]
#[case::systemone("/systemone")]
#[case::v1_decisions("/v1/decisions")]
#[case::decisions("/decisions")]
#[tokio::test]
async fn route_only_post_is_allowed(#[case] path: &str) {
    let (application, _log) = harness(Ports::default());
    let response = get(&application, path).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[rstest]
#[case::missing_suffix("/v1/decision")]
#[case::bare_decision("/decision")]
#[case::systemone_trailing_slash("/systemone/")]
#[case::decisions_trailing_slash("/v1/decisions/")]
#[tokio::test]
async fn route_other_paths_are_not_routes(#[case] path: &str) {
    let (application, _log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, DECISIONS).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::v1_systemone("/v1/systemone")]
#[case::systemone("/systemone")]
#[case::v1_decisions("/v1/decisions")]
#[case::decisions("/decisions")]
#[tokio::test]
async fn route_missing_key_is_unauthorized_before_the_body(#[case] path: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, None, path, "{not json").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let expected = json(
        r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#,
    );
    assert_eq!(body_json(response).await, expected);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(recorded.prepares.is_empty());
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::systemone(DecisionRoute::SystemOne, CallType::Asystemone, r#""asystemone""#)]
#[case::decisions(DecisionRoute::Decisions, CallType::Adecisions, r#""adecisions""#)]
fn route_call_types_are_the_litellm_route_types(
    #[case] route: DecisionRoute,
    #[case] expected: CallType,
    #[case] encoded: &str,
) {
    assert_eq!(route.call_type(), expected);
    assert_eq!(serde_json::to_string(&route.call_type()).unwrap(), encoded);
}

#[rstest]
#[case::v1_systemone("/v1/systemone")]
#[case::systemone("/systemone")]
#[tokio::test]
async fn flow_systemone_paths_validate_and_dispatch_asystemone(#[case] path: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, SYSTEMONE).await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.prepares, vec![data(SYSTEMONE)]);
    assert_eq!(
        recorded.hooks,
        vec![(DecisionRoute::SystemOne, data(SYSTEMONE))]
    );
    assert_eq!(
        recorded.dispatches,
        vec![(DecisionRoute::SystemOne, data(SYSTEMONE))]
    );
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::v1_decisions("/v1/decisions")]
#[case::decisions("/decisions")]
#[tokio::test]
async fn flow_decisions_paths_validate_and_dispatch_adecisions(#[case] path: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, DECISIONS).await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.prepares, vec![data(DECISIONS)]);
    assert_eq!(
        recorded.hooks,
        vec![(DecisionRoute::Decisions, data(DECISIONS))]
    );
    assert_eq!(
        recorded.dispatches,
        vec![(DecisionRoute::Decisions, data(DECISIONS))]
    );
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::v1_systemone("/v1/systemone")]
#[case::systemone("/systemone")]
#[tokio::test]
async fn flow_systemone_paths_reject_openai_bodies(#[case] path: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, DECISIONS).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(recorded.prepares.is_empty());
    assert!(recorded.dispatches.is_empty());
    assert_eq!(recorded.failures.len(), 1);
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::v1_decisions("/v1/decisions")]
#[case::decisions("/decisions")]
#[tokio::test]
async fn flow_decisions_paths_reject_systemone_bodies(#[case] path: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, SYSTEMONE).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(recorded.prepares.is_empty());
    assert!(recorded.dispatches.is_empty());
    assert_eq!(recorded.failures.len(), 1);
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::malformed("{not json")]
#[case::array("[]")]
#[case::null("null")]
#[case::text("\"text\"")]
#[tokio::test]
async fn flow_unparsable_body_answers_invalid_request_before_dispatch(#[case] text: &str) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), "/decisions", text).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_text(response).await;
    assert!(body.starts_with("Invalid Decisions request: "));
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(recorded.prepares.is_empty());
    assert!(recorded.dispatches.is_empty());
    assert_eq!(recorded.failures.len(), 1);
    assert!(recorded.failures[0].0.is_empty());
    let DecisionsRouteError::InvalidRequest { detail, model } = &recorded.failures[0].1 else {
        panic!("an unparsable body is an invalid request");
    };
    assert!(!detail.is_empty());
    assert!(model.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[rstest]
#[case::systemone_with_model(
    "/systemone",
    r#"{"model":"jev","state":1,"questions":{"q":{"type":"noul","instructions":"Urgent?"}}}"#,
    "jev"
)]
#[case::decisions_with_model(
    "/decisions",
    r#"{"model":"luna","input":"heavy traffic","questions":[]}"#,
    "luna"
)]
#[case::decisions_with_number_model(
    "/decisions",
    r#"{"model":7,"input":"heavy traffic","questions":[]}"#,
    "7"
)]
#[case::decisions_with_null_model(
    "/decisions",
    r#"{"model":null,"input":"heavy traffic","questions":[]}"#,
    ""
)]
#[case::decisions_with_safety_identifier(
    "/decisions",
    r#"{"model":"luna","input":"heavy traffic","questions":[],"safety_identifier":7}"#,
    "luna"
)]
#[case::decisions_without_model(
    "/decisions",
    r#"{"state":"heavy","questions":{"q":{"type":"noul","instructions":"Urgent?"}}}"#,
    ""
)]
#[tokio::test]
async fn flow_validation_failure_uses_the_body_model(
    #[case] path: &str,
    #[case] text: &str,
    #[case] expected: &str,
) {
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), path, text).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_text(response).await;
    assert!(body.starts_with("Invalid Decisions request: "));
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.failures.len(), 1);
    assert_eq!(recorded.failures[0].0, data(text));
    let DecisionsRouteError::InvalidRequest { model, .. } = &recorded.failures[0].1 else {
        panic!("a failed validation is an invalid request");
    };
    assert_eq!(model.as_str(), expected);
    assert!(recorded.prepares.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_safety_identifier_is_ignored_by_validation_and_reaches_dispatch() {
    let text = r#"{"model":"judge","input":"heavy traffic","questions":[{"type":"predicate","instructions":"Spam?"}],"safety_identifier":7}"#;
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), "/decisions", text).await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        recorded.dispatches,
        vec![(DecisionRoute::Decisions, data(text))]
    );
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_stream_true_is_not_special_cased() {
    let text = r#"{"model":"judge","input":"heavy traffic","questions":[{"type":"predicate","name":"spam","instructions":"Spam?"}],"stream":true}"#;
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), "/v1/decisions", text).await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        recorded.dispatches,
        vec![(DecisionRoute::Decisions, data(text))]
    );
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

fn decision_body_with_input(input: &str) -> String {
    let encoded = serde_json::to_string(input).expect("a JSON string");
    format!(
        r#"{{"model":"judge","input":{encoded},"questions":[{{"type":"predicate","name":"spam","instructions":"Spam?"}}]}}"#
    )
}

fn decision_body_of_size(bytes: usize) -> String {
    let empty = decision_body_with_input("");
    let padding = bytes
        .checked_sub(empty.len())
        .expect("the size fits the fixture");
    let text = decision_body_with_input(&"x".repeat(padding));
    assert_eq!(text.len(), bytes);
    text
}

#[tokio::test]
async fn flow_oversized_body_answers_invalid_request() {
    let limit = TransportLimits::DEFAULT.body_bytes;
    let text = decision_body_of_size(limit.saturating_add(1));
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), "/decisions", &text).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_text(response).await;
    assert!(body.starts_with("Invalid Decisions request: "));
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(recorded.prepares.is_empty());
    assert!(recorded.dispatches.is_empty());
    assert_eq!(recorded.failures.len(), 1);
    assert!(recorded.failures[0].0.is_empty());
    let DecisionsRouteError::InvalidRequest { model, .. } = &recorded.failures[0].1 else {
        panic!("an oversized body is an invalid request");
    };
    assert!(model.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_body_at_the_limit_still_dispatches() {
    let text = decision_body_of_size(TransportLimits::DEFAULT.body_bytes);
    let (application, log) = harness(Ports::default());
    let response = post(&application, Some(master_caller()), "/decisions", &text).await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.dispatches.len(), 1);
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_pipeline_runs_preparation_then_hook_then_dispatch() {
    let ports = Ports {
        log: Arc::default(),
        prepared: Some(data(r#"{"prepared":true}"#)),
        hooked: Some(data(r#"{"hooked":true}"#)),
        response: None,
        prepare_error: None,
        hook_error: None,
        dispatch_error: None,
        answer: AnswerPorts::default(),
    };
    let (application, log) = harness(ports);
    let response = post(
        &application,
        Some(master_caller()),
        "/v1/decisions",
        DECISIONS,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.prepares, vec![data(DECISIONS)]);
    assert_eq!(
        recorded.hooks,
        vec![(DecisionRoute::Decisions, data(r#"{"prepared":true}"#))]
    );
    assert_eq!(
        recorded.dispatches,
        vec![(DecisionRoute::Decisions, data(r#"{"hooked":true}"#))]
    );
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_preparation_failure_runs_the_exception_handler() {
    let failure = ProxyHookError::Http {
        status: 502,
        detail: "the planner is down".to_owned(),
    };
    let ports = Ports {
        log: Arc::default(),
        prepared: None,
        hooked: None,
        response: None,
        prepare_error: Some(failure.clone()),
        hook_error: None,
        dispatch_error: None,
        answer: AnswerPorts::default(),
    };
    let (application, log) = harness(ports);
    let response = post(&application, Some(master_caller()), "/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(response).await, "the planner is down");
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.failures.len(), 1);
    assert_eq!(recorded.failures[0].0, data(DECISIONS));
    assert!(matches!(
        &recorded.failures[0].1,
        DecisionsRouteError::Pipeline(raised) if *raised == failure
    ));
    assert!(recorded.hooks.is_empty());
    assert!(recorded.dispatches.is_empty());
    // preparation made no logging object, so the handler gets none
    assert_eq!(recorded.failure_logging, vec![false]);
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_pre_call_hook_failure_runs_the_exception_handler() {
    let failure = ProxyHookError::Other("the guardrail rejected".to_owned());
    let ports = Ports {
        log: Arc::default(),
        prepared: Some(data(r#"{"prepared":true}"#)),
        hooked: None,
        response: None,
        prepare_error: None,
        hook_error: Some(failure.clone()),
        dispatch_error: None,
        answer: AnswerPorts::default(),
    };
    let (application, log) = harness(ports);
    let response = post(&application, Some(master_caller()), "/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(response).await, "the guardrail rejected");
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.failures.len(), 1);
    assert_eq!(recorded.failures[0].0, data(r#"{"prepared":true}"#));
    assert!(matches!(
        &recorded.failures[0].1,
        DecisionsRouteError::Pipeline(raised) if *raised == failure
    ));
    assert_eq!(recorded.prepares.len(), 1);
    assert!(recorded.dispatches.is_empty());
    assert_eq!(recorded.failure_logging, vec![true]);
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_dispatch_failure_is_the_dispatch_answer() {
    let failure = ProxyHookError::Http {
        status: 504,
        detail: "the judge timed out".to_owned(),
    };
    let ports = Ports {
        log: Arc::default(),
        prepared: None,
        hooked: Some(data(r#"{"hooked":true}"#)),
        response: None,
        prepare_error: None,
        hook_error: None,
        dispatch_error: Some(failure.clone()),
        answer: AnswerPorts::default(),
    };
    let (application, log) = harness(ports);
    let response = post(
        &application,
        Some(master_caller()),
        "/v1/decisions",
        DECISIONS,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body_text(response).await, failure.to_string());
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(recorded.failures.is_empty());
    assert_eq!(
        recorded.dispatches,
        vec![(DecisionRoute::Decisions, data(r#"{"hooked":true}"#))]
    );
    assert!(recorded.statuses.is_empty());
    assert!(recorded.successes.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_success_returns_the_pipeline_response_as_json() {
    let payload = r#"{"model":"judge","score":0.5,"answers":[]}"#;
    let ports = Ports {
        log: Arc::default(),
        prepared: None,
        hooked: None,
        response: Some(json(payload)),
        prepare_error: None,
        hook_error: None,
        dispatch_error: None,
        answer: AnswerPorts::default(),
    };
    let (application, log) = harness(ports);
    let response = post(
        &application,
        Some(master_caller()),
        "/v1/decisions",
        DECISIONS,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .expect("a content type")
        .to_str()
        .expect("UTF-8")
        .to_owned();
    assert_eq!(content_type, "application/json");
    assert_eq!(body_json(response).await, json(payload));
    assert!(
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failures
            .is_empty()
    );
}

fn answering(response: Json, answer: AnswerPorts) -> Ports {
    Ports {
        log: Arc::default(),
        prepared: None,
        hooked: None,
        response: Some(response),
        prepare_error: None,
        hook_error: None,
        dispatch_error: None,
        answer,
    }
}

fn litellm_header_answer() -> AnswerPorts {
    AnswerPorts {
        call_id: "call-1".to_owned(),
        key: KeyHeaderView {
            tpm_limit: Some(10),
            rpm_limit: None,
            max_budget: None,
            spend: None,
            allowed_model_region: None,
        },
        logging: Some(LoggingHeaderView {
            cost_breakdown: None,
            call_type: "adecisions".to_owned(),
            litellm_params: Some(json_map(
                r#"{"litellm_metadata":{"deployment":"openai/judge"}}"#,
            )),
            response_timing_metrics: None,
        }),
        version: Some("1.105.1".to_owned()),
        hidden_params: json_map(
            r#"{"model_id":"deployment-1","cache_key":"cache-1","api_base":"https://judge.example?key=secret","response_cost":0.5,"additional_headers":{"x-judge-region":"eu"}}"#,
        ),
        success_response: None,
        success_error: None,
        success_data: None,
        response_headers: HeaderMap::new(),
    }
}

#[tokio::test]
async fn flow_success_sends_the_litellm_headers() {
    // the request model, the response model and the dispatcher's logging deployment all differ, so each model header proves its source
    let body = r#"{"model":"luna","input":"heavy traffic","questions":[{"type":"predicate","name":"spam","instructions":"Spam?"}]}"#;
    let payload = json(r#"{"model":"served-alias","answers":[]}"#);
    let (application, _log) = harness(answering(payload.clone(), litellm_header_answer()));
    let response = post(&application, Some(master_caller()), "/v1/decisions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_header(&response, "x-litellm-call-id", "call-1");
    assert_header(&response, "x-litellm-model-id", "deployment-1");
    assert_header(&response, "x-litellm-model-name", "openai/judge");
    assert_header(&response, "x-litellm-cache-key", "cache-1");
    assert_header(
        &response,
        "x-litellm-model-api-base",
        "https://judge.example",
    );
    assert_header(&response, "x-judge-region", "eu");
    assert_header(&response, "x-litellm-response-cost", "0.5");
    assert_header(&response, "x-litellm-key-tpm-limit", "10");
    assert_header(&response, "x-litellm-version", "1.105.1");
    assert_eq!(body_json(response).await, payload);
}

#[tokio::test]
async fn flow_success_reads_the_model_and_limits_from_the_request() {
    let body = r#"{"model":"judge","input":"heavy traffic","questions":[{"type":"predicate","name":"spam","instructions":"Spam?"}],"litellm_metadata":{"model_info":{"id":"deployment-2"}},"metadata":{"model_group":"judge","litellm-key-remaining-requests-judge":5}}"#;
    let answer = AnswerPorts {
        call_id: "call-4".to_owned(),
        key: KeyHeaderView::default(),
        logging: None,
        version: None,
        hidden_params: JsonMap::new(),
        success_response: None,
        success_error: None,
        success_data: None,
        response_headers: HeaderMap::new(),
    };
    let (application, _log) = harness(answering(json(r#"{"model":"judge"}"#), answer));
    let response = post(&application, Some(master_caller()), "/decisions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_value(&response, "x-litellm-model-id").as_deref(),
        Some("deployment-2")
    );
    assert_eq!(
        header_value(&response, "x-litellm-key-remaining-requests-judge").as_deref(),
        Some("5")
    );
    assert_eq!(body_json(response).await, json(r#"{"model":"judge"}"#));
}

// the post-call hook's own response and hidden params, so the refreshed headers prove they come from it
fn post_call_hook_answer() -> AnswerPorts {
    let mut guardrail_headers = HeaderMap::new();
    guardrail_headers.insert("x-guardrail-ran", HeaderValue::from_static("yes"));
    AnswerPorts {
        call_id: "call-2".to_owned(),
        key: KeyHeaderView::default(),
        logging: None,
        version: None,
        hidden_params: json_map(r#"{"model_id":"deployment-1"}"#),
        success_response: Some(json(
            r#"{"model":"judge","answers":[{"name":"spam","probability":0.9}],"_hidden_params":{"model_id":"post-hook-model","callback_duration_ms":12.5,"additional_headers":{"x-post-hook-hidden":"yes"}}}"#,
        )),
        success_error: None,
        success_data: None,
        response_headers: guardrail_headers,
    }
}

#[tokio::test]
async fn flow_post_call_hook_replaces_the_answer_and_its_headers_reach_the_client() {
    let original =
        json(r#"{"model":"judge","answers":[],"_hidden_params":{"model_id":"deployment-1"}}"#);
    let (application, log) = harness(answering(original.clone(), post_call_hook_answer()));
    let response = post(&application, Some(master_caller()), "/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_header(&response, "x-litellm-call-id", "call-2");
    // the identity headers still come from the dispatch hidden params, while the timing and extra headers come from the hook's response
    assert_header(&response, "x-litellm-model-id", "deployment-1");
    assert_header(&response, "x-litellm-callback-duration-ms", "12.5");
    assert_header(&response, "x-post-hook-hidden", "yes");
    assert_header(&response, "x-guardrail-ran", "yes");
    let rewritten = json(r#"{"model":"judge","answers":[{"name":"spam","probability":0.9}]}"#);
    assert_eq!(body_json(response).await, rewritten);
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        recorded.statuses,
        vec![("call-2".to_owned(), "success".to_owned())]
    );
    assert_eq!(recorded.successes.len(), 1);
    assert_eq!(recorded.successes[0].0, "call-2");
    assert_eq!(recorded.successes[0].1, data(DECISIONS));
    assert_eq!(recorded.successes[0].2, original);
    assert_eq!(recorded.header_bodies, vec![rewritten]);
    assert!(recorded.failures.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_success_hook_failure_runs_the_exception_handler() {
    let failure = ProxyHookError::Http {
        status: 502,
        detail: "the guardrail is down".to_owned(),
    };
    let answer = AnswerPorts {
        call_id: "call-3".to_owned(),
        key: KeyHeaderView::default(),
        logging: None,
        version: None,
        hidden_params: JsonMap::new(),
        success_response: None,
        success_error: Some(failure.clone()),
        success_data: None,
        response_headers: HeaderMap::new(),
    };
    let (application, log) = harness(answering(json(r#"{"model":"judge"}"#), answer));
    let response = post(&application, Some(master_caller()), "/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(response).await, "the guardrail is down");
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        recorded.statuses,
        vec![("call-3".to_owned(), "success".to_owned())]
    );
    assert_eq!(recorded.failures.len(), 1);
    assert_eq!(recorded.failures[0].0, data(DECISIONS));
    assert!(matches!(
        &recorded.failures[0].1,
        DecisionsRouteError::Pipeline(raised) if *raised == failure
    ));
    assert!(recorded.header_bodies.is_empty());
    assert_eq!(recorded.failure_logging, vec![true]);
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_post_call_hook_data_reaches_the_headers() {
    let answer = AnswerPorts {
        call_id: "call-5".to_owned(),
        key: KeyHeaderView::default(),
        logging: None,
        version: None,
        hidden_params: JsonMap::new(),
        success_response: None,
        success_error: None,
        success_data: Some(data(
            r#"{"model":"judge","metadata":{"model_group":"judge","litellm-key-remaining-requests-judge":7}}"#,
        )),
        response_headers: HeaderMap::new(),
    };
    let (application, _log) = harness(answering(json(r#"{"model":"judge"}"#), answer));
    let response = post(&application, Some(master_caller()), "/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_value(&response, "x-litellm-key-remaining-requests-judge").as_deref(),
        Some("7")
    );
    assert_eq!(body_json(response).await, json(r#"{"model":"judge"}"#));
}
