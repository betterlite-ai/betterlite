use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;

use super::super::SkillCalls;
use super::super::binding::{CreateArguments, bind};
use super::super::error::SkillCallError;
use super::support::{arguments, logging_state, number, object, state_for, text};
use crate::state::ServerState;

fn unused_state() -> Arc<ServerState> {
    state_for("http://127.0.0.1:1", "config-key", None)
}

fn bad_request_with_type(body_type: Option<&str>) -> SkillCallError {
    let mut details = ResponseDetails::<400>::for_provider("bad".to_owned(), None, "anthropic");
    details.body_type = body_type.map(str::to_owned);
    SkillCallError::from_class(ErrorClass::BadRequest(Box::new(details)))
}

#[test]
fn skill_call_error_keeps_the_provider_error_type_or_falls_back_for_none() {
    let named = bad_request_with_type(Some("custom_type"));
    assert_eq!(named.status, 400);
    assert_eq!(named.error_type, "custom_type");
    let none_text = bad_request_with_type(Some("None"));
    assert_eq!(none_text.error_type, "invalid_request_error");
    let absent = bad_request_with_type(None);
    assert_eq!(absent.error_type, "invalid_request_error");
}

#[test]
fn an_internal_skill_call_error_is_a_500_that_carries_the_message() {
    let error = SkillCallError::internal("store is down".to_owned());

    assert_eq!(error.status, 500);
    assert!(error.message.contains("store is down"));
    assert!(matches!(error.class, ErrorClass::InternalServer(_)));
}

#[tokio::test]
async fn wrong_typed_display_title_is_a_400_naming_it() {
    let state = unused_state();
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[("display_title", number(7))]);

    let error = calls.create(args, &mut log, Vec::new()).await.unwrap_err();

    assert_eq!(error.status, 400);
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(
        error.message,
        "the display_title field does not have the declared type"
    );
}

#[tokio::test]
async fn wrong_typed_limit_is_a_400_naming_limit() {
    let state = unused_state();
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[("limit", text("many"))]);

    let error = calls.list(args, &mut log).await.unwrap_err();

    assert_eq!(error.status, 400);
    assert_eq!(
        error.message,
        "the limit field does not have the declared type"
    );
}

#[tokio::test]
async fn missing_skill_id_is_a_400_naming_skill_id() {
    let state = unused_state();
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();

    let error = calls.get(arguments(&[]), &mut log).await.unwrap_err();

    assert_eq!(error.status, 400);
    assert_eq!(
        error.message,
        "the skill_id field does not have the declared type"
    );
    let delete_error = calls.delete(arguments(&[]), &mut log).await.unwrap_err();
    assert_eq!(delete_error.status, 400);
    assert_eq!(
        delete_error.message,
        "the skill_id field does not have the declared type"
    );
}

#[tokio::test]
async fn wrong_typed_api_key_is_a_400_naming_api_key() {
    let state = unused_state();
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[("skill_id", text("skill_1")), ("api_key", number(1))]);

    let error = calls.get(args, &mut log).await.unwrap_err();

    assert_eq!(error.status, 400);
    assert_eq!(
        error.message,
        "the api_key field does not have the declared type"
    );
}

#[tokio::test]
async fn wrong_typed_extra_headers_is_a_400_naming_extra_headers() {
    let state = unused_state();
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let args = arguments(&[
        ("skill_id", text("skill_1")),
        ("extra_headers", object(&[("bad name", text("x"))])),
    ]);

    let error = calls.get(args, &mut log).await.unwrap_err();

    assert_eq!(error.status, 400);
    assert_eq!(
        error.message,
        "the extra_headers field does not have the declared type"
    );
}

#[tokio::test]
async fn negative_timeout_is_a_400_naming_timeout() {
    let state = unused_state();
    let calls = SkillCalls::new(&state);
    let mut log = logging_state();
    let negative = serde_json::Number::from_f64(-1.0).expect("a finite number");
    let args = arguments(&[
        ("skill_id", text("skill_1")),
        ("timeout", Json::Number(negative)),
    ]);

    let error = calls.get(args, &mut log).await.unwrap_err();

    assert_eq!(error.status, 400);
    assert_eq!(
        error.message,
        "the timeout field does not have the declared type"
    );
}

#[test]
fn unknown_keys_land_in_kwargs_and_named_keys_are_consumed() {
    let args = arguments(&[
        ("display_title", text("Demo")),
        ("description", text("kept")),
        ("api_key", text("key")),
        ("mystery", number(4)),
    ]);

    let bound: CreateArguments = bind(args).expect("the arguments bind");

    assert_eq!(bound.display_title.as_deref(), Some("Demo"));
    assert_eq!(bound.kwargs.get("description"), Some(&text("kept")));
    assert_eq!(bound.kwargs.get("api_key"), Some(&text("key")));
    assert_eq!(bound.kwargs.get("mystery"), Some(&number(4)));
    assert!(!bound.kwargs.contains_key("display_title"));
}
