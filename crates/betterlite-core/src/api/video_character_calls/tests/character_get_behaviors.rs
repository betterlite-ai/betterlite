#![cfg(test)]

use std::time::Duration;

use betterlite_error::error::ErrorClass;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::video_edits::response::CharacterKind;
use rstest::rstest;

use super::support::{
    CALL_ID, Fixture, INITIAL_CALL_TYPE, MOCK_JSON, Reply, full_get_call, headers, json,
};
use crate::api::video_character_calls::CharacterOutcome;

fn id_params(character_id: &str) -> indexmap::IndexMap<String, Json> {
    indexmap::IndexMap::from([(
        "character_id".to_owned(),
        Json::Text(character_id.to_owned()),
    )])
}

#[test]
fn video_get_character_mock_string_and_object() {
    let mut from_string = full_get_call();
    from_string.character_id = "Mocked".to_owned();
    from_string.mock_response = Some(Json::Text(MOCK_JSON.to_owned()));
    let mut fixture = Fixture::new();
    let character = match fixture.get(&from_string).expect("the mock answers") {
        CharacterOutcome::Done(character) => character,
        CharacterOutcome::Pending(_) => panic!("a mock answers directly"),
    };
    assert_eq!(character.id, "char-9");
    assert_eq!(character.name, "Mocked");
    assert_eq!(character.object, CharacterKind::Character);
    assert!(fixture.handler.gets.is_empty());
    assert_eq!(fixture.state().call_type, INITIAL_CALL_TYPE);
    assert!(fixture.state().optional_params.is_empty());

    let mut from_object = full_get_call();
    from_object.mock_response = Some(json(MOCK_JSON));
    let mut object_fixture = Fixture::answering(Reply::Failed {
        status_code: Some(500),
        message: "the handler must not run",
    });
    let object_character = match object_fixture.get(&from_object).expect("the mock answers") {
        CharacterOutcome::Done(answered) => answered,
        CharacterOutcome::Pending(_) => panic!("a mock answers directly"),
    };
    assert_eq!(object_character.name, "Mocked");
    assert!(object_fixture.handler.gets.is_empty());
}

#[test]
fn video_get_character_carries_the_callers_provider() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.custom_llm_provider = "azure".to_owned();

    let character = match fixture.get(&call).expect("the handler answers") {
        CharacterOutcome::Done(character) => character,
        CharacterOutcome::Pending(_) => panic!("a direct answer is done"),
    };
    assert_eq!(character, super::support::character());
    let seen = &fixture.handler.gets[0];
    assert_eq!(seen.character_id, "char-1");
    assert_eq!(seen.provider, "azure");
    assert_eq!(seen.logged.custom_llm_provider.as_deref(), Some("azure"));
    assert!(!seen.is_async);
    assert_eq!(seen.timeout, Duration::from_secs(600));
}

#[tokio::test]
async fn avideo_get_character_defaults_and_openai() {
    let mut fixture = Fixture::new();
    let call = full_get_call();

    let character = fixture.aget(&call).await.expect("the handler answers");

    assert_eq!(character, super::support::character());
    let seen = &fixture.handler.gets[0];
    assert_eq!(seen.provider, "openai");
    assert!(seen.is_async);
    assert_eq!(seen.timeout, Duration::from_secs(600));
}

#[tokio::test]
async fn avideo_get_character_context_propagation() {
    let mut fixture = Fixture::answering(Reply::Deferred);
    let call = full_get_call();

    let character = fixture.aget(&call).await.expect("the future answers");

    assert_eq!(character, super::support::character());
    let seen = &fixture.handler.gets[0];
    assert_eq!(seen.logged.model, "");
    assert_eq!(seen.logged.call_type, "video_get_character");
    assert_eq!(seen.logged.user.as_deref(), Some("max"));
    assert_eq!(seen.logged.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(seen.logged.optional_params, id_params("char-1"));
    assert_eq!(
        seen.logged.litellm_params,
        indexmap::IndexMap::from([
            ("litellm_call_id".to_owned(), Json::Text(CALL_ID.to_owned())),
            ("character_id".to_owned(), Json::Text("char-1".to_owned())),
        ])
    );
}

#[test]
fn get_character_request_params() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.extra_headers = Some(headers());
    call.extra.insert("mockless".to_owned(), Json::Bool(true));

    fixture.get(&call).expect("the handler answers");

    let params = &fixture.handler.gets[0].litellm_params;
    let names: Vec<&str> = params.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        vec!["api_key", "litellm_call_id", "mockless", "user"]
    );
    assert_eq!(
        params.get("api_key"),
        Some(&JsonValue::Text("sk-test".to_owned()))
    );
    assert_eq!(
        params.get("litellm_call_id"),
        Some(&JsonValue::Text(CALL_ID.to_owned()))
    );
    assert!(!params.contains_key("character_id"));
    assert!(!params.contains_key("timeout"));
    assert!(!params.contains_key("custom_llm_provider"));
    assert_eq!(fixture.handler.gets[0].extra_headers, Some(headers()));
    assert_eq!(
        fixture.handler.gets[0].logged.optional_params,
        id_params("char-1")
    );
}

#[test]
fn get_character_logging_updates() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.custom_llm_provider = "azure".to_owned();

    fixture.get(&call).expect("the handler answers");

    assert_eq!(fixture.handler.gets[0].provider, "azure");
    let state = fixture.state();
    assert_eq!(state.model, "");
    assert_eq!(state.call_type, "video_get_character");
    assert_eq!(state.user.as_deref(), Some("max"));
    assert_eq!(state.custom_llm_provider.as_deref(), Some("azure"));
    assert_eq!(state.optional_params, id_params("char-1"));
    assert_eq!(
        state.litellm_params,
        indexmap::IndexMap::from([
            ("litellm_call_id".to_owned(), Json::Text(CALL_ID.to_owned())),
            ("character_id".to_owned(), Json::Text("char-1".to_owned())),
        ])
    );
}

#[test]
fn get_a_provider_without_a_video_config_is_unsupported() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.custom_llm_provider = "anthropic".to_owned();

    let failure = fixture.get(&call).expect_err("no video config answers");

    assert_eq!(
        failure.error.to_string(),
        "video get character is not supported for anthropic"
    );
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("expected a bad request, got {:?}", failure.class);
    };
    assert_eq!(failure.class.metadata().status_code, 400);
    assert_eq!(
        details.message,
        "video get character is not supported for anthropic"
    );
    assert_eq!(details.provider.as_deref(), Some("anthropic"));
    assert_eq!(details.model.as_deref(), Some(""));
    assert!(fixture.handler.gets.is_empty());
    assert_eq!(fixture.state().call_type, INITIAL_CALL_TYPE);
}

#[test]
fn get_a_provider_betterlite_does_not_know_answers_400() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.custom_llm_provider = "acme".to_owned();

    let failure = fixture.get(&call).expect_err("acme is no provider");

    assert!(failure.error.to_string().contains("acme"));
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("expected a bad request, got {:?}", failure.class);
    };
    assert_eq!(
        details.message,
        "\"acme\" is not a provider betterlite knows"
    );
    assert_eq!(details.provider.as_deref(), Some("acme"));
    assert_eq!(details.model.as_deref(), Some(""));
    assert!(fixture.handler.gets.is_empty());
}

#[test]
fn get_edenai_reaches_the_character_handler() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.custom_llm_provider = "edenai".to_owned();
    assert!(matches!(
        fixture
            .get(&call)
            .expect("the Eden video config is installed"),
        CharacterOutcome::Done(_)
    ));
    let seen = &fixture.handler.gets[0];
    assert_eq!(seen.provider, "edenai");
    assert_eq!(seen.logged.custom_llm_provider.as_deref(), Some("edenai"));
}

#[rstest]
#[case::zero(Some(0.0_f64))]
#[case::absent(None)]
fn get_falsey_timeout_falls_back_to_the_request_timeout(#[case] timeout: Option<f64>) {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.timeout = timeout;

    fixture.get(&call).expect("the handler answers");

    assert_eq!(fixture.handler.gets[0].timeout, Duration::from_secs(1_234));
}

#[test]
fn get_truthy_timeout_passes_through() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.timeout = Some(2.5_f64);

    fixture.get(&call).expect("the handler answers");

    assert_eq!(fixture.handler.gets[0].timeout, Duration::from_millis(2500));
}

#[test]
fn get_handler_failure_with_status_keeps_its_class() {
    let mut fixture = Fixture::answering(Reply::Failed {
        status_code: Some(429),
        message: "slow down",
    });

    let failure = fixture
        .get(&full_get_call())
        .expect_err("the handler fails");

    let ErrorClass::RateLimit(details) = &failure.class else {
        panic!("expected a rate limit, got {:?}", failure.class);
    };
    assert_eq!(details.context.provider.as_deref(), Some("openai"));
    assert_eq!(details.context.model.as_deref(), Some(""));
    assert!(details.context.message.contains("slow down"));
}

#[test]
fn get_handler_failure_without_status_is_an_api_connection() {
    let mut fixture = Fixture::answering(Reply::Failed {
        status_code: None,
        message: "the client broke",
    });

    let failure = fixture
        .get(&full_get_call())
        .expect_err("the handler fails");

    let ErrorClass::ApiConnection(context) = &failure.class else {
        panic!("expected an api connection, got {:?}", failure.class);
    };
    assert_eq!(context.provider.as_deref(), Some("openai"));
    assert!(context.message.contains("the client broke"));
}

#[test]
fn get_a_wrongly_typed_user_is_a_bad_request() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.extra.insert(
        "user".to_owned(),
        Json::Number(serde_json::Number::from(5_i64)),
    );

    let failure = fixture.get(&call).expect_err("the user is not text");

    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("expected a bad request, got {:?}", failure.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.body_param.as_deref(), Some("user"));
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("openai"));
    assert!(fixture.handler.gets.is_empty());
}

#[test]
fn get_mock_invalid_json_is_a_value_error() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.mock_response = Some(Json::Text("not json".to_owned()));

    let failure = fixture.get(&call).expect_err("the mock is no JSON");

    assert_eq!(
        failure.error.to_string(),
        "the mock response is not valid JSON"
    );
    assert!(matches!(failure.class, ErrorClass::ApiConnection(_)));
    assert!(fixture.handler.gets.is_empty());
}

#[test]
fn get_mock_with_the_wrong_shape_is_a_value_error() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.mock_response = Some(json(r#"{"created_at":"yesterday"}"#));

    let failure = fixture
        .get(&call)
        .expect_err("created_at is not an integer");

    assert!(
        failure
            .error
            .to_string()
            .contains("the mock response does not match a character object")
    );
    assert!(matches!(failure.class, ErrorClass::ApiConnection(_)));
    assert!(fixture.handler.gets.is_empty());
}

#[test]
fn get_mock_answers_before_the_provider_is_read() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.custom_llm_provider = "acme".to_owned();
    call.mock_response = Some(json(MOCK_JSON));

    let character = match fixture.get(&call).expect("the mock answers first") {
        CharacterOutcome::Done(character) => character,
        CharacterOutcome::Pending(_) => panic!("a mock answers directly"),
    };
    assert_eq!(character.name, "Mocked");
    assert!(fixture.handler.gets.is_empty());
}

#[tokio::test]
async fn get_with_the_async_flag_returns_the_pending_future() {
    let mut fixture = Fixture::answering(Reply::Deferred);
    let mut call = full_get_call();
    call.is_async = true;

    let character = match fixture.get(&call).expect("the handler raises a future") {
        CharacterOutcome::Pending(pending) => pending.await.expect("the future answers"),
        CharacterOutcome::Done(_) => panic!("the async flag asks for the future"),
    };
    assert_eq!(character, super::support::character());
    assert!(fixture.handler.gets[0].is_async);
}

#[tokio::test]
async fn get_a_pending_failure_is_mapped() {
    let mut fixture = Fixture::answering(Reply::DeferredFailure {
        status_code: Some(401),
        message: "the future failed",
    });
    let mut call = full_get_call();
    call.is_async = true;

    let outcome = fixture.get(&call).expect("the handler raises a future");
    let CharacterOutcome::Pending(pending) = outcome else {
        panic!("the async flag asks for the future");
    };
    let failure = pending.await.expect_err("the future fails");

    let ErrorClass::Authentication(details) = &failure.class else {
        panic!(
            "expected an authentication failure, got {:?}",
            failure.class
        );
    };
    assert_eq!(details.status.0, 401);
    assert!(details.message.contains("the future failed"));
}

// extra_query and extra_body are accepted and never forwarded on a character call
#[test]
fn get_extra_query_and_body_are_not_forwarded() {
    let mut fixture = Fixture::new();
    let mut call = full_get_call();
    call.extra_query = Some(indexmap::IndexMap::from([(
        "api-version".to_owned(),
        Json::Text("2024-01-01".to_owned()),
    )]));
    call.extra_body = Some(indexmap::IndexMap::from([(
        "metadata".to_owned(),
        Json::Bool(true),
    )]));

    fixture.get(&call).expect("the handler answers");

    let params = &fixture.handler.gets[0].litellm_params;
    assert!(!params.contains_key("api-version"));
    assert!(!params.contains_key("metadata"));
}
