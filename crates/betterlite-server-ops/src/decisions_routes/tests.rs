#![cfg(test)]

pub(crate) mod support;

use std::sync::Arc;
use std::sync::PoisonError;

use axum::http::StatusCode;
use betterlite_core::routes::CallType;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use rstest::rstest;

use self::support::{
    DECISIONS, Ports, SYSTEMONE, body_json, body_text, data, get, harness, json, post,
};
use super::error::DecisionsRouteError;
use super::state::DecisionRoute;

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

#[tokio::test]
async fn flow_oversized_body_answers_invalid_request() {
    const OVER_LIMIT: usize = TransportLimits::DEFAULT.body_bytes + 1;
    let text = "x".repeat(OVER_LIMIT);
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
async fn flow_pipeline_runs_preparation_then_hook_then_dispatch() {
    let ports = Ports {
        log: Arc::default(),
        prepared: Some(data(r#"{"prepared":true}"#)),
        hooked: Some(data(r#"{"hooked":true}"#)),
        response: None,
        prepare_error: None,
        hook_error: None,
        dispatch_error: None,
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
    };
    let (application, log) = harness(ports);
    let response = post(&application, Some(master_caller()), "/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(response).await, "the planner is down");
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.failures.len(), 1);
    assert_eq!(recorded.failures[0].0, data(DECISIONS));
    assert_eq!(
        recorded.failures[0].1,
        DecisionsRouteError::Pipeline(failure)
    );
    assert!(recorded.hooks.is_empty());
    assert!(recorded.dispatches.is_empty());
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
    };
    let (application, log) = harness(ports);
    let response = post(&application, Some(master_caller()), "/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(response).await, "the guardrail rejected");
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.failures.len(), 1);
    assert_eq!(recorded.failures[0].0, data(r#"{"prepared":true}"#));
    assert_eq!(
        recorded.failures[0].1,
        DecisionsRouteError::Pipeline(failure)
    );
    assert_eq!(recorded.prepares.len(), 1);
    assert!(recorded.dispatches.is_empty());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(recorded);
}

#[tokio::test]
async fn flow_dispatch_failure_runs_the_exception_handler() {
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
    };
    let (application, log) = harness(ports);
    let response = post(
        &application,
        Some(master_caller()),
        "/v1/decisions",
        DECISIONS,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(response).await, "the judge timed out");
    let recorded = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(recorded.failures.len(), 1);
    assert_eq!(recorded.failures[0].0, data(r#"{"hooked":true}"#));
    assert_eq!(
        recorded.failures[0].1,
        DecisionsRouteError::Pipeline(failure)
    );
    assert_eq!(recorded.hooks.len(), 1);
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
