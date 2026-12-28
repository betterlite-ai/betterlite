use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::decisions::Json as LogJson;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::json;

use crate::hosted_platform_dispatch::handler::HandlerError;
use crate::regional_host_dispatch::error::DispatchError;

use super::support::{ChatFixture, ChatRecorder, chat_dispatch, headers, params, secret};

// prepare is sync, so the arm keeps the passed key as it came and execute runs the key chain through the live reader
#[rstest]
#[case::passed_key(Some("sk-request"), Some("sk-request"))]
#[case::no_passed_key(None, None)]
fn gigachat_passes_the_passed_key_through(
    #[case] passed: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut fixture = ChatFixture::baseline();
    fixture.provider = String::from("gigachat");
    fixture.api_key = passed.map(secret);
    fixture.settings.api_key = Some(secret("sk-global"));
    fixture.settings.gigachat_key = Some(secret("sk-section"));
    let handler = ChatRecorder::succeeding();
    let (outcome, _state) = chat_dispatch(ChatConfigTag::GigaChat, &fixture, &handler);
    outcome.expect("the gigachat arm answers");
    assert_eq!(
        handler
            .first()
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        expected.map(str::to_owned)
    );
}

#[test]
fn gigachat_request_headers_win_over_the_global_headers() {
    let mut fixture = ChatFixture::baseline();
    fixture.provider = String::from("gigachat");
    fixture.headers = Some(headers(&[("x-request", "1")]));
    fixture.settings.headers = Some(headers(&[("x-global", "2")]));
    let handler = ChatRecorder::succeeding();
    let (outcome, _state) = chat_dispatch(ChatConfigTag::GigaChat, &fixture, &handler);
    outcome.expect("the gigachat arm answers");
    assert_eq!(
        handler.first().headers,
        Some(headers(&[("x-request", "1")]))
    );
}

#[test]
fn gigachat_global_headers_fill_in_for_an_empty_request_map() {
    let mut fixture = ChatFixture::baseline();
    fixture.provider = String::from("gigachat");
    fixture.headers = Some(headers(&[]));
    fixture.settings.headers = Some(headers(&[("x-global", "2")]));
    let handler = ChatRecorder::succeeding();
    let (outcome, _state) = chat_dispatch(ChatConfigTag::GigaChat, &fixture, &handler);
    outcome.expect("the gigachat arm answers");
    assert_eq!(handler.first().headers, Some(headers(&[("x-global", "2")])));
}

#[test]
fn gigachat_without_any_headers_passes_an_empty_map() {
    let fixture = ChatFixture::baseline();
    let handler = ChatRecorder::succeeding();
    let (outcome, _state) = chat_dispatch(ChatConfigTag::GigaChat, &fixture, &handler);
    outcome.expect("the gigachat arm answers");
    assert_eq!(handler.first().headers, Some(headers(&[])));
}

#[test]
fn gigachat_passes_the_base_and_provider_config_as_they_came() {
    let mut fixture = ChatFixture::baseline();
    fixture.provider = String::from("gigachat");
    fixture.model = String::from("GigaChat");
    fixture.api_base = Some(String::from("https://gigachat.example/v1"));
    fixture.provider_config = Some(ChatConfigTag::GigaChat);
    fixture.optional_params = params(r#"{"temperature":1}"#);
    fixture.litellm_params = params(r#"{"user":"oracle"}"#);
    let handler = ChatRecorder::succeeding();
    let (outcome, _state) = chat_dispatch(ChatConfigTag::GigaChat, &fixture, &handler);
    outcome.expect("the gigachat arm answers");
    let call = handler.first();
    assert_eq!(call.api_base, fixture.api_base);
    assert_eq!(call.provider_config, Some(ChatConfigTag::GigaChat));
    assert_eq!(call.model, "GigaChat");
    assert_eq!(call.custom_llm_provider, "gigachat");
    assert_eq!(call.optional_params, fixture.optional_params);
    assert_eq!(call.litellm_params, fixture.litellm_params);
    assert_eq!(call.messages, fixture.messages);
}

#[test]
fn gigachat_logs_the_handler_error_with_the_resolved_headers() {
    let mut fixture = ChatFixture::baseline();
    fixture.provider = String::from("gigachat");
    fixture.headers = Some(headers(&[("x-scope", "tenant")]));
    let handler = ChatRecorder::failing(503);
    let (outcome, state) = chat_dispatch(ChatConfigTag::GigaChat, &fixture, &handler);
    assert!(matches!(
        outcome,
        Err(DispatchError::Handler(HandlerError::Upstream {
            status_code: 503
        }))
    ));
    assert_eq!(
        state.model_call_details.get("original_response"),
        Some(&LogJson::Text(String::from(
            "the provider answered with status 503"
        )))
    );
    let args = serde_json::to_value(
        state
            .model_call_details
            .get("additional_args")
            .expect("the failure logged its additional args"),
    )
    .expect("the additional args serialize");
    assert_eq!(
        args.get("headers").and_then(|given| given.get("x-scope")),
        Some(&json!("tenant"))
    );
}
