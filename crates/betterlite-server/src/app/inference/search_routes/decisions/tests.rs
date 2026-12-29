#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::state::{
    DecisionPreparation as _, DecisionRoute, ExceptionInput, PreparationInput,
    SharedExceptionHandler as _,
};
use rstest::rstest;
use tower::ServiceExt as _;

use super::decisions_router;
use super::failures::DecisionFailures;
use super::preparation::DecisionSetup;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::user_router::UserRouterSource;
use crate::auth_context::testing::master_caller;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const NO_QUESTIONS: &str = r#"{"model":"decider"}"#;
const DECISIONS: &str = r#"{"model":"judge","input":"heavy traffic","questions":[{"type":"predicate","name":"spam","instructions":"Spam?"}]}"#;
const SYSTEMONE: &str = r#"{"model":"judge","state":"heavy traffic","questions":{"urgent":{"type":"noul","instructions":"Urgent?"}}}"#;
const MOCKED: &str = r#"{"model":"judge","input":"heavy traffic","questions":[{"type":"predicate","name":"spam","instructions":"Spam?"}],"mock_testing_fallbacks":true}"#;
const LOGGED_MODEL: &str = r#"{"model":"judge","call_type":"adecisions","start_time":"2026-12-25T00:00:00+00:00","litellm_call_id":"call-1","function_id":"","litellm_params":{"model_info":{"id":"logged-model"}}}"#;
const REDACTOR_KEY_LENGTH: usize = 20;
const REFUSED_CALL_ID: &str = "call-refused";

fn application(state: &Arc<ServerState>) -> Router {
    let calls = router_calls(state).unwrap();
    let users = Arc::new(UserRouterSource {
        state: Arc::clone(state),
    });
    decisions_router(&users, &calls).layer(Extension(master_caller()))
}

async fn post(application: Router, path: &str, body: &'static str) -> Response {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    application.oneshot(request).await.unwrap()
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn header_text<'response>(response: &'response Response, name: &str) -> Option<&'response str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn request_parts() -> Parts {
    Request::post("/v1/decisions")
        .body(())
        .unwrap()
        .into_parts()
        .0
}

fn logging_state(init: &str) -> LoggingState {
    let parsed: LoggingInit = serde_json::from_str(init).unwrap();
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        parsed,
        setup,
        &Redactor::new(REDACTOR_KEY_LENGTH).unwrap(),
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

// a pre-call step that stamps the call id into the data and then refuses, as a key or budget check does
struct RefusingStep;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for RefusingStep {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let mut data = input.data;
        data.insert(
            "litellm_call_id".to_owned(),
            JsonValue::from(REFUSED_CALL_ID),
        );
        Err(PreCallError {
            failure: PreCallFailure::Http {
                status: 401,
                detail: JsonValue::from("the key is blocked"),
            },
            data,
        })
    }
}

// the body check runs before the pre-call step, so a body with no questions is _invalid_request's 400 on every path, with no provider called
#[rstest]
#[case::systemone("/systemone")]
#[case::v1_systemone("/v1/systemone")]
#[case::decisions("/decisions")]
#[case::v1_decisions("/v1/decisions")]
#[tokio::test]
async fn decisions_router_answers_every_path(#[case] path: &str) {
    let state = state_for(&empty_config());
    let response = post(application(&state), path, NO_QUESTIONS).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await;
    assert!(text.contains("Invalid Decisions request"), "{text}");
}

#[tokio::test]
async fn decisions_router_refuses_a_list_body() {
    let state = state_for(&empty_config());
    let body = r#"[{"model":"decider","input":"hello"}]"#;
    let response = post(application(&state), "/v1/decisions", body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await;
    assert!(text.contains("Invalid Decisions request"), "{text}");
}

#[tokio::test]
async fn decisions_router_needs_a_caller() {
    let state = state_for(&empty_config());
    let calls = router_calls(&state).unwrap();
    let users = Arc::new(UserRouterSource { state });
    let response = post(decisions_router(&users, &calls), "/v1/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// llm_router None and user_model None: a body without api_key, api_base or router_settings_override is route_request's ProxyModelNotFoundError
#[rstest]
#[case::decisions("/v1/decisions", DECISIONS, "/decisions")]
#[case::systemone("/v1/systemone", SYSTEMONE, "/systemone")]
#[tokio::test]
async fn decisions_without_a_router_name_no_model(
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] route: &str,
) {
    let state = state_for(&empty_config());
    let response = post(application(&state), path, body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await;
    let expected = format!("{route}: Invalid model name passed in model=judge");
    assert!(text.contains(&expected), "{text}");
}

#[tokio::test]
async fn decisions_refuse_the_gated_mock_params() {
    let state = state_for(&empty_config());
    let response = post(application(&state), "/v1/decisions", MOCKED).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await;
    let expected = "Mock testing request params are disabled on this proxy: mock_testing_fallbacks";
    assert!(text.contains(expected), "{text}");
}

// gather(during_call_hook, route_request): the hook's refusal ends the call before the not-found answer
#[tokio::test]
async fn a_during_call_refusal_ends_the_decisions_call() {
    let state = state_for(&empty_config());
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let response = post(application(&state), "/v1/decisions", DECISIONS).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await;
    assert!(text.contains("blocked by moderation"), "{text}");
    assert!(!text.contains("Invalid model name"), "{text}");
    assert_eq!(
        hooks.calls().during,
        vec![HookCallType::Known(CallType::Adecisions)]
    );
}

#[tokio::test]
async fn a_pre_call_refusal_keeps_the_stamped_data() {
    let setup = DecisionSetup {
        step: Arc::new(RefusingStep),
    };
    let raw: RequestData = serde_json::from_str(DECISIONS).unwrap();
    let parts = request_parts();
    let key = caller();
    let refused = setup
        .prepare(PreparationInput {
            key: &key,
            data: &raw,
            request: &parts,
            route: DecisionRoute::Decisions,
        })
        .await;
    let Err(DecisionsRouteError::PreCall { data, .. }) = refused else {
        panic!("the refusal is a pre-call error");
    };
    assert_eq!(
        data.get("litellm_call_id").and_then(JsonValue::as_str),
        Some(REFUSED_CALL_ID)
    );
    assert_eq!(data.get("model").and_then(JsonValue::as_str), Some("judge"));
}

// _handle_llm_api_exception reads the call id off the data common_processing_pre_call_logic stamped, not off the raw body
#[tokio::test]
async fn a_pre_call_refusal_answers_with_its_call_id() {
    let state = state_for(&empty_config());
    let failures = DecisionFailures {
        state: Arc::clone(&state),
    };
    let mut stamped = JsonMap::new();
    stamped.insert(
        "litellm_call_id".to_owned(),
        JsonValue::from(REFUSED_CALL_ID),
    );
    let raw: RequestData = serde_json::from_str(DECISIONS).unwrap();
    let parts = request_parts();
    let key = caller();
    let response = failures
        .answer(ExceptionInput {
            key: &key,
            data: &raw,
            error: DecisionsRouteError::PreCall {
                failure: PreCallFailure::Http {
                    status: 401,
                    detail: JsonValue::from("the key is blocked"),
                },
                data: Box::new(stamped),
            },
            route: DecisionRoute::Decisions,
            request: &parts,
            logging: None,
        })
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_text(&response, "x-litellm-call-id"),
        Some(REFUSED_CALL_ID)
    );
}

// maybe_get_model_id reads the pre-call logging object, so a failure after preparation reports the deployment
#[rstest]
#[case::logged(true, Some("logged-model"))]
#[case::before_preparation(false, None)]
#[tokio::test]
async fn the_failure_handler_reads_the_logged_model_id(
    #[case] logged: bool,
    #[case] expected: Option<&str>,
) {
    let state = state_for(&empty_config());
    let failures = DecisionFailures {
        state: Arc::clone(&state),
    };
    let logging = Mutex::new(logging_state(LOGGED_MODEL));
    let raw: RequestData = serde_json::from_str(DECISIONS).unwrap();
    let parts = request_parts();
    let key = caller();
    let response = failures
        .answer(ExceptionInput {
            key: &key,
            data: &raw,
            error: DecisionsRouteError::Pipeline(ProxyHookError::Http {
                status: 400,
                detail: "refused".to_owned(),
            }),
            route: DecisionRoute::Decisions,
            request: &parts,
            logging: logged.then_some(&logging),
        })
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(header_text(&response, "x-litellm-model-id"), expected);
}
