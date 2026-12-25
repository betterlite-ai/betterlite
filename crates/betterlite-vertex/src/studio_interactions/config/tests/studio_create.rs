use betterlite_config::sections::studio_identity::{DEFAULT_API_BASE, Settings as StudioSettings};
use betterlite_http::interactions::base::access::InteractionAccess;
use betterlite_http::interactions::base::{Logging, Params, RequestHeaders};
use betterlite_http::interactions::create::asynchronous::async_create_interaction;
use betterlite_http::interactions::create::synchronous::create_interaction;
use betterlite_http::interactions::create::{
    CreateInteractionConfig, CreateOutcome, TransformRequest,
};
use betterlite_http::interactions::get::EnvironmentRequest;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;

use super::super::GoogleInteractionsConfig;
use super::super::error::GoogleInteractionError;
use super::support::{
    StreamHarness, assert_header, assert_json, assert_no_request, assert_provider_failure, clients,
    create_provider, create_request, hidden_header, params_for, request_header, request_headers,
    secret, serving, set_text, studio_config, studio_config_with, upstream,
};
use crate::studio_interactions::error::StudioInteractionError;

const REPLY_BODY: &str = r#"{"id":"int-1","object":"interaction","model":"gemini-2.5-flash","status":"completed","usage":{"total_tokens":123456789012345678901234567890},"mystery":123456789012345678901234567890}"#;
const HUGE: &str = "123456789012345678901234567890";

fn studio_settings(environment_key: Option<&str>) -> StudioSettings {
    StudioSettings {
        environment_key: environment_key.map(secret),
        generic_api_key: None,
        api_base: DEFAULT_API_BASE.to_owned(),
    }
}

fn studio_for_call() -> GoogleInteractionsConfig {
    let harness = StreamHarness::new(IndexMap::new());
    studio_config(&harness.handles)
}

fn assert_reply_hidden_headers(response: &InteractionsApiResponse) {
    assert_eq!(
        hidden_header(response, "headers", "x-reply").as_deref(),
        Some("seen")
    );
    assert_eq!(
        hidden_header(response, "additional_headers", "llm_provider-x-reply").as_deref(),
        Some("seen")
    );
    assert_eq!(
        hidden_header(
            response,
            "additional_headers",
            "x-ratelimit-remaining-requests"
        )
        .as_deref(),
        Some("7")
    );
    assert_eq!(
        hidden_header(
            response,
            "additional_headers",
            "llm_provider-x-ratelimit-remaining-requests"
        )
        .as_deref(),
        Some("7")
    );
}

#[tokio::test]
async fn studio_access_answers_none_from_both_forms() {
    let config = studio_for_call();
    let params = Params::new();
    let access = InteractionAccess::access(&config, &params).await.unwrap();
    assert!(access.is_none(), "the async access step is skipped");
    let blocking = config.access_blocking(&params).unwrap();
    assert!(blocking.is_none(), "the blocking access step is skipped");
}

#[tokio::test]
async fn studio_create_sends_key_headers_and_folds_request_body() {
    let server = serving("200 OK", &[("x-reply", "seen")], REPLY_BODY);
    let params = params_for(&server);
    let mut optional = Params::new();
    set_text(&mut optional, "response_mime_type", "application/json");
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(
        Some("gemini/gemini-2.5-flash"),
        Some(&input),
        &optional,
        &params,
    );
    request.api_key = Some(&key);
    let config = studio_for_call();
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let CreateOutcome::Response(response) = outcome else {
        panic!("a non-streaming create answers the reply");
    };
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(sent.line, "POST /v1beta/interactions HTTP/1.1");
    assert_header(&sent.head, "x-goog-api-key", "typed-key");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_header(&sent.head, "Api-Revision", "2026-05-20");
    assert_json(
        &sent.body,
        r#"{"model":"gemini-2.5-flash","input":"hello","response_format":{"type":"text","mime_type":"application/json"}}"#,
    );
    assert_eq!(response.id.as_deref(), Some("int-1"));
    assert_eq!(response.status.as_deref(), Some("completed"));
    assert_eq!(
        hidden_header(&response, "headers", "x-reply").as_deref(),
        Some("seen")
    );
}

#[test]
fn studio_create_preserves_numbers_and_hidden_headers() {
    let config = studio_for_call();
    let answer = upstream(
        200,
        &[("x-reply", "seen"), ("x-ratelimit-remaining-requests", "7")],
        REPLY_BODY,
    );
    let mut logging = Logging::default();
    let response = <GoogleInteractionsConfig as CreateInteractionConfig>::transform_response(
        &config,
        Some("gemini-2.5-flash"),
        &answer,
        &mut logging,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_string(&response.usage).unwrap(),
        format!(r#"{{"total_tokens":{HUGE}}}"#)
    );
    assert_eq!(
        serde_json::to_string(&response.extra).unwrap(),
        format!(r#"{{"mystery":{HUGE}}}"#)
    );
    assert_reply_hidden_headers(&response);
}

#[test]
fn studio_create_logs_post_call() {
    let config = studio_for_call();
    let answer = upstream(200, &[("x-reply", "seen")], REPLY_BODY);
    let mut logging = Logging::default();
    <GoogleInteractionsConfig as CreateInteractionConfig>::transform_response(
        &config,
        Some("gemini-2.5-flash"),
        &answer,
        &mut logging,
    )
    .unwrap();
    assert_eq!(
        logging.model_call_details.get("original_response"),
        Some(&JsonValue::Text(REPLY_BODY.to_owned()))
    );
    let expected = JsonValue::Object(IndexMap::from([(
        "complete_input_dict".to_owned(),
        JsonValue::Object(IndexMap::new()),
    )]));
    assert_eq!(
        logging.model_call_details.get("additional_args"),
        Some(&expected)
    );
}

#[test]
fn studio_create_transform_request_keeps_declared_options() {
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut optional = Params::new();
    set_text(&mut optional, "previous_interaction_id", "prev-1");
    set_text(&mut optional, "response_mime_type", "application/json");
    optional.insert("stream".to_owned(), JsonValue::Bool(true));
    optional.insert("agent_config".to_owned(), JsonValue::Bool(true));
    let input = InteractionInput::Text("hello".to_owned());
    let params = Params::new();
    let headers = RequestHeaders::new();
    let request = TransformRequest {
        model: Some("gemini/gemini-2.5-flash"),
        agent: None,
        input: Some(&input),
        optional_params: &optional,
        litellm_params: &params,
        headers: &headers,
    };
    let body =
        <GoogleInteractionsConfig as CreateInteractionConfig>::transform_request(&config, &request)
            .unwrap();
    let encoded = serde_json::to_string(&body).expect("the body is JSON");
    assert_json(
        &encoded,
        r#"{"model":"gemini-2.5-flash","input":"hello","stream":true,"previous_interaction_id":"prev-1","response_format":{"type":"text","mime_type":"application/json"}}"#,
    );
}

#[test]
fn studio_create_transform_request_targets_an_agent() {
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let params = Params::new();
    let headers = RequestHeaders::new();
    let request = TransformRequest {
        model: None,
        agent: Some("ag-1"),
        input: None,
        optional_params: &params,
        litellm_params: &params,
        headers: &headers,
    };
    let body =
        <GoogleInteractionsConfig as CreateInteractionConfig>::transform_request(&config, &request)
            .unwrap();
    let encoded = serde_json::to_string(&body).expect("the body is JSON");
    assert_json(&encoded, r#"{"agent":"ag-1"}"#);
}

#[test]
fn studio_create_environment_without_litellm_params_omits_the_key() {
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config_with(studio_settings(Some("env-key")), &harness.handles);
    let key = secret("typed-key");
    let caller = RequestHeaders::new();
    let request = EnvironmentRequest {
        headers: &caller,
        model: "gemini-2.5-flash",
        litellm_params: None,
        api_key: Some(&key),
        access: None,
    };
    let headers = <GoogleInteractionsConfig as CreateInteractionConfig>::validate_environment(
        &config, &request,
    )
    .unwrap();
    assert_eq!(request_header(&headers, "x-goog-api-key"), None);
    assert_eq!(
        request_header(&headers, "Content-Type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        request_header(&headers, "Api-Revision").as_deref(),
        Some("2026-05-20")
    );
}

#[test]
fn studio_create_environment_prefers_the_typed_key() {
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config_with(studio_settings(Some("env-key")), &harness.handles);
    let key = secret("typed-key");
    let params = Params::new();
    let caller = RequestHeaders::new();
    let request = EnvironmentRequest {
        headers: &caller,
        model: "gemini-2.5-flash",
        litellm_params: Some(&params),
        api_key: Some(&key),
        access: None,
    };
    let headers = <GoogleInteractionsConfig as CreateInteractionConfig>::validate_environment(
        &config, &request,
    )
    .unwrap();
    assert_eq!(
        request_header(&headers, "x-goog-api-key").as_deref(),
        Some("typed-key")
    );
    assert_eq!(
        request_header(&headers, "Content-Type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        request_header(&headers, "Api-Revision").as_deref(),
        Some("2026-05-20")
    );
}

#[tokio::test]
async fn studio_create_setting_key_supplies_missing_header() {
    let server = serving("200 OK", &[], REPLY_BODY);
    let params = params_for(&server);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config_with(studio_settings(Some("env-key")), &harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let CreateOutcome::Response(response) = outcome else {
        panic!("a non-streaming create answers the reply");
    };
    let sent = server.finish().expect("the fixture saw the request");
    assert_header(&sent.head, "x-goog-api-key", "env-key");
    assert_eq!(response.id.as_deref(), Some("int-1"));
}

#[tokio::test]
async fn studio_create_caller_headers_are_overridden_and_kept() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    request.extra_headers = request_headers(&[
        ("Content-Type", "text/plain"),
        ("Api-Revision", "2000-01-01"),
        ("X-Caller", "kept"),
    ]);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    async_create_interaction(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();
    let sent = server.finish().expect("the fixture saw the request");
    assert_header(&sent.head, "Content-Type", "application/json");
    assert_header(&sent.head, "Api-Revision", "2026-05-20");
    assert_header(&sent.head, "X-Caller", "kept");
    assert_header(&sent.head, "x-goog-api-key", "typed-key");
}

#[tokio::test]
async fn studio_create_missing_key_fails_before_request() {
    let server = serving("200 OK", &[], "{}");
    let params = params_for(&server);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the missing key fails");
    };
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::MissingApiKey)
    ));
    assert_no_request(server);
}

#[test]
fn studio_create_blocking_transport_posts_the_request() {
    let server = serving("200 OK", &[], REPLY_BODY);
    let params = params_for(&server);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = create_interaction(&config, &mut clients, &mut logging, None, &request)
        .expect("the blocking create succeeds");
    let CreateOutcome::Response(response) = outcome else {
        panic!("a non-streaming create answers the reply");
    };
    let sent = server.finish().expect("the fixture saw the request");
    assert_eq!(sent.line, "POST /v1beta/interactions HTTP/1.1");
    assert_header(&sent.head, "x-goog-api-key", "typed-key");
    assert_json(
        &sent.body,
        r#"{"model":"gemini-2.5-flash","input":"hello"}"#,
    );
    assert_eq!(response.id.as_deref(), Some("int-1"));
}
