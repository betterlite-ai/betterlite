use std::sync::Arc;

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use betterlite_azure::assistants::error::AssistantsRunError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::assistant_run_sdk::error::AssistantRunError;
use betterlite_error::envelope::WireField;
use betterlite_openai::thread_runs::error::ThreadRunsError;

use crate::api::assistant_dispatch::error::{AssistantDispatchError, AssistantFailure};
use crate::api::request_intake::IntakeCaller;
use crate::error_handlers::request::ErrorRequest;
use crate::state::ServerState;

use super::super::errors::provider::provider_exception;
use super::super::errors::{ExceptionView, route_error};
use super::super::generator::PlainSteps;
use super::super::state::RunRouteState;
use super::support::{
    FakeDispatch, FakeHooks, body_json, json, post, run_reply, run_state, send, server_with,
    server_without_models,
};

const RUN_URI: &str = "/v1/threads/thread_a/runs";

#[tokio::test]
async fn assistant_run_input_errors() {
    malformed_bodies().await;
    duplicate_thread_id().await;
    no_router().await;
    no_router_without_deployments().await;
    sdk_null_code_is_unhandled().await;
    http_exception_keeps_its_status().await;
    numeric_code_wins_over_status().await;
    failure_hooks_see_the_request_data().await;
    provider_stream_error_attributes().await;
    provider_error_fallbacks().await;
    null_type_reaches_the_polling_body().await;
    failure_hooks_see_the_exception_detail().await;
}

async fn failure_response(
    body: &str,
    dispatch: FakeDispatch,
) -> (StatusCode, JsonValue, Arc<FakeHooks>) {
    let hooks = Arc::new(FakeHooks::new());
    let run = run_state(
        Some(Arc::new(dispatch)),
        Arc::clone(&hooks),
        Arc::new(PlainSteps),
    );
    let response = send(server_with(""), run, post(RUN_URI, body)).await;
    let status = response.status();
    (status, body_json(response).await, hooks)
}

async fn malformed_bodies() {
    for (body, expected) in [
        ("{", "JSON"),
        ("", "JSON"),
        ("null", "'NoneType' object has no attribute 'pop'"),
        ("[]", "'list' object has no attribute 'pop'"),
        ("1", "'int' object has no attribute 'pop'"),
        ("1.5", "'float' object has no attribute 'pop'"),
        ("true", "'bool' object has no attribute 'pop'"),
        ("\"x\"", "'str' object has no attribute 'pop'"),
    ] {
        let dispatch = FakeDispatch::polled(run_reply("run_a", "completed"));
        let (status, envelope, hooks) = failure_response(body, dispatch).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body {body:?}");
        assert_eq!(envelope["error"]["type"], json!("None"));
        assert_eq!(envelope["error"]["param"], json!("None"));
        assert_eq!(envelope["error"]["code"], json!("500"));
        let message = envelope["error"]["message"].as_str().expect("a message");
        assert!(message.contains(expected), "body {body:?}: {message}");
        assert_eq!(hooks.failure_calls().len(), 1);
    }
}

async fn duplicate_thread_id() {
    let dispatch = FakeDispatch::failing(
        "litellm.router.Router.factory_function.<locals>.async_wrapper() got multiple values for keyword argument 'thread_id'",
    );
    let (status, envelope, hooks) = failure_response(
        r#"{"assistant_id":"asst_a","thread_id":"thread_b"}"#,
        dispatch,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let message = envelope["error"]["message"].as_str().expect("a message");
    assert!(
        message.contains("multiple values for keyword argument 'thread_id'"),
        "{message}"
    );
    assert_eq!(hooks.failure_calls().len(), 1);
}

async fn no_router() {
    let hooks = Arc::new(FakeHooks::new());
    let run = run_state(
        None::<Arc<FakeDispatch>>,
        Arc::clone(&hooks),
        Arc::new(PlainSteps),
    );
    let response = send(
        server_with(""),
        run,
        post(RUN_URI, r#"{"assistant_id":"asst_a"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let envelope = body_json(response).await;
    assert_eq!(
        envelope["error"]["message"],
        json!("{'error': 'No models configured on proxy'}")
    );
    assert_eq!(envelope["error"]["type"], json!("None"));
    assert_eq!(envelope["error"]["param"], json!("None"));
    assert_eq!(envelope["error"]["code"], json!("500"));
    assert_eq!(hooks.failure_calls().len(), 1);
}

async fn no_router_without_deployments() {
    let server = server_without_models();
    let run = Arc::new(RunRouteState::production(&server));
    let response = send(
        Arc::clone(&server),
        run,
        post(RUN_URI, r#"{"assistant_id":"asst_a"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let envelope = body_json(response).await;
    assert_eq!(
        envelope["error"]["message"],
        json!("{'error': 'No models configured on proxy'}")
    );
}

async fn sdk_null_code_is_unhandled() {
    let body = br#"{"error": {"message": "missing", "code": null}}"#.to_vec();
    let error = AssistantDispatchError::Run(Box::new(AssistantRunError::Dispatch(
        AssistantsRunError::Runs(ThreadRunsError::Status(404, body)),
    )));
    let (status, envelope, hooks) =
        failure_response(r#"{"assistant_id":"asst_a"}"#, FakeDispatch::error(error)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        envelope,
        json!({"error": {"message": "Internal server error", "type": "internal_server_error"}})
    );
    assert_eq!(hooks.failure_calls().len(), 1);
}

async fn http_exception_keeps_its_status() {
    let server = server_with("");
    let caller = bare_caller(&server);
    let view = ExceptionView::http(String::from("bad request"), 400);
    let response = route_error(error_request(&server, &caller), &view);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await,
        json!({"error": {"message": "bad request", "type": "None", "param": "None", "code": "400"}})
    );
}

async fn numeric_code_wins_over_status() {
    let server = server_with("");
    let caller = bare_caller(&server);
    let view = ExceptionView {
        message: String::from("conflict"),
        error_type: WireField::Text(String::from("my_error")),
        param: WireField::MISSING,
        code: WireField::Text(String::from("409")),
        status: Some(502),
        detail: None,
    };
    let response = route_error(error_request(&server, &caller), &view);
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(response).await,
        json!({"error": {"message": "conflict", "type": "my_error", "param": "None", "code": "409"}})
    );
}

async fn failure_hooks_see_the_request_data() {
    let hooks = Arc::new(FakeHooks::new());
    let dispatch = FakeDispatch::failing("stream broke");
    let run = run_state(
        Some(Arc::new(dispatch)),
        Arc::clone(&hooks),
        Arc::new(PlainSteps),
    );
    let response = send(
        server_with(""),
        run,
        post(RUN_URI, r#"{"assistant_id":"asst_a"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let calls = hooks.failure_calls();
    assert_eq!(calls.len(), 1);
    assert!(
        matches!(calls[0].data.get("assistant_id"), Some(JsonValue::String(value)) if value == "asst_a")
    );
}

fn provider_error(error: ThreadRunsError) -> AssistantDispatchError {
    AssistantDispatchError::Run(Box::new(AssistantRunError::Dispatch(
        AssistantsRunError::Runs(error),
    )))
}

async fn provider_stream_error_attributes() {
    let body =
        br#"{"message":"overloaded","type":"server_error","param":"thread_id","code":"oops"}"#;
    let (status, _envelope, hooks) = failure_response(
        r#"{"assistant_id":"asst_a"}"#,
        FakeDispatch::error(provider_error(ThreadRunsError::ProviderError {
            body: body.to_vec(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let view = &hooks.failure_calls()[0].view;
    assert_eq!(view.message, "overloaded");
    assert_eq!(
        view.error_type,
        WireField::Text(String::from("server_error"))
    );
    assert_eq!(view.param, WireField::Text(String::from("thread_id")));
    assert_eq!(view.code, WireField::Text(String::from("oops")));
    assert_eq!(view.status, None);
}

async fn provider_error_fallbacks() {
    stream_error_fallbacks();
    status_body_fallbacks().await;
}

fn stream_error_fallbacks() {
    for (body, message, code) in [
        (
            br#"{"message":""}"#.as_slice(),
            "An error occurred during streaming",
            WireField::Null,
        ),
        (
            br#"{"message":"m","code":429}"#.as_slice(),
            "m",
            WireField::Text(String::from("429")),
        ),
        (
            br#""boom""#.as_slice(),
            "An error occurred during streaming",
            WireField::Null,
        ),
    ] {
        let view = provider_exception(&ThreadRunsError::ProviderError {
            body: body.to_vec(),
        });
        assert_eq!(view.message, message);
        assert_eq!(view.code, code);
        assert_eq!(view.error_type, WireField::Null);
        assert_eq!(view.param, WireField::Null);
        assert_eq!(view.status, None);
    }
}

async fn status_body_fallbacks() {
    for (body, message) in [
        (br#""boom""#.to_vec(), "Error code: 400 - boom"),
        // a body that is not UTF-8 loses its text: the message is only the status line
        (vec![0xff, 0xfe], "Error code: 400"),
    ] {
        let (status, envelope, hooks) = failure_response(
            r#"{"assistant_id":"asst_a"}"#,
            FakeDispatch::error(provider_error(ThreadRunsError::Status(400, body))),
        )
        .await;
        // neither body carries a code, so int("None") fails and the route answers the unhandled 500
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            envelope,
            json!({"error": {"message": "Internal server error", "type": "internal_server_error"}})
        );
        assert_eq!(hooks.failure_calls()[0].view.message, message);
    }
}

async fn null_type_reaches_the_polling_body() {
    let body = br#"{"error":{"message":"m","code":"429"}}"#.to_vec();
    let (status, envelope, hooks) = failure_response(
        r#"{"assistant_id":"asst_a"}"#,
        FakeDispatch::error(provider_error(ThreadRunsError::Status(400, body))),
    )
    .await;
    // the provider body carries no type, and to_dict keeps that null in the polling body
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(envelope["error"]["type"], json!(null));
    assert_eq!(envelope["error"]["param"], json!(null));
    assert_eq!(envelope["error"]["code"], json!("429"));
    assert_eq!(hooks.failure_calls().len(), 1);
}

async fn failure_hooks_see_the_exception_detail() {
    for (class, expected) in [
        ("RateLimitError", Some("slow down")),
        ("BadRequestError", None),
    ] {
        let failure = AssistantFailure {
            class: String::from(class),
            status: Some(400),
            kind: WireField::Null,
            param: WireField::Null,
            code: WireField::Null,
            message: String::from("slow down"),
        };
        let (status, _envelope, hooks) = failure_response(
            r#"{"assistant_id":"asst_a"}"#,
            FakeDispatch::error(AssistantDispatchError::Failure {
                failure: Box::new(failure),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(hooks.failure_calls()[0].view.detail.as_deref(), expected);
    }
}

fn error_request<'request>(
    server: &'request Arc<ServerState>,
    caller: &'request IntakeCaller,
) -> ErrorRequest<'request> {
    ErrorRequest {
        method: &Method::POST,
        path: caller.uri.path(),
        headers: &caller.headers,
        span: None,
        span_logger: None,
        otel_v2: false,
        notices: server.proxy_diagnostics.notices.as_ref(),
        include_call_id_in_error_body: server
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
    }
}

fn bare_caller(server: &Arc<ServerState>) -> IntakeCaller {
    IntakeCaller {
        server: Some(Arc::clone(server)),
        auth: None,
        uri: Uri::from_static(RUN_URI),
        headers: HeaderMap::new(),
        host: None,
        client_host: None,
        event_recorder: None,
        tasks: None,
    }
}
