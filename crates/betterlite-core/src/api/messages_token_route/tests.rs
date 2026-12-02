#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use serde_json::to_string;

use super::{MessagesTokenRouteInput, project, proxy_exception_detail};
use crate::api::api_boundaries::ApiLimits;

// the body the count route reads a model, messages, tools and system out of
fn request_fields() -> JsonObject {
    JsonObject::from([
        ("model".to_owned(), Json::Text("gpt-4o".to_owned())),
        (
            "messages".to_owned(),
            Json::List(vec![Json::Object(JsonObject::from([(
                "role".to_owned(),
                Json::Text("user".to_owned()),
            )]))]),
        ),
        (
            "tools".to_owned(),
            Json::List(vec![Json::Object(JsonObject::from([(
                "type".to_owned(),
                Json::Text("function".to_owned()),
            )]))]),
        ),
        ("system".to_owned(), Json::Text("be terse".to_owned())),
    ])
}

#[test]
fn project_reads_the_request_fields() {
    let input = project(request_fields(), Some("call-1".to_owned())).unwrap();
    assert_eq!(input.call_id.as_deref(), Some("call-1"));
    assert_eq!(input.model.as_deref(), Some("gpt-4o"));
    assert_eq!(input.messages.len(), 1);
    assert_eq!(
        input.messages[0].get("role"),
        Some(&Json::Text("user".to_owned()))
    );
    assert_eq!(input.tools.as_ref().map(Vec::len), Some(1));
    assert_eq!(
        input.tools.as_ref().and_then(|tools| tools[0].get("type")),
        Some(&Json::Text("function".to_owned()))
    );
    assert_eq!(input.system, Some(Json::Text("be terse".to_owned())));
}

#[test]
fn required_carries_the_projected_fields() {
    let call = project(request_fields(), Some("call-1".to_owned()))
        .unwrap()
        .required()
        .unwrap();
    assert_eq!(call.call_id.as_deref(), Some("call-1"));
    assert_eq!(call.model, "gpt-4o");
    assert_eq!(call.messages.len(), 1);
    assert_eq!(call.tools.as_ref().map(Vec::len), Some(1));
    assert_eq!(call.system, Some(Json::Text("be terse".to_owned())));
}

#[test]
fn project_defaults_absent_and_null_fields() {
    let absent = project(JsonObject::new(), None).unwrap();
    assert_eq!(absent.call_id, None);
    assert_eq!(absent.model, None);
    assert!(absent.messages.is_empty());
    assert_eq!(absent.tools, None);
    assert_eq!(absent.system, None);
    let null_fields = JsonObject::from([
        ("model".to_owned(), Json::Null),
        ("messages".to_owned(), Json::Null),
        ("tools".to_owned(), Json::Null),
        ("system".to_owned(), Json::Null),
    ]);
    let nulled = project(null_fields, None).unwrap();
    assert_eq!(nulled.model, None);
    assert!(nulled.messages.is_empty());
    assert_eq!(nulled.tools, None);
    assert_eq!(nulled.system, None);
}

#[rstest]
#[case::model_bool(
    JsonObject::from([("model".to_owned(), Json::Bool(true))]),
    "model must be a string"
)]
#[case::model_list(
    JsonObject::from([("model".to_owned(), Json::List(Vec::new()))]),
    "model must be a string"
)]
#[case::messages_text(
    JsonObject::from([("messages".to_owned(), Json::Text("hi".to_owned()))]),
    "messages must be a list of objects"
)]
#[case::message_item(
    JsonObject::from([(
        "messages".to_owned(),
        Json::List(vec![Json::Text("hi".to_owned())]),
    )]),
    "messages must be a list of objects"
)]
#[case::tools_object(
    JsonObject::from([("tools".to_owned(), Json::Object(JsonObject::new()))]),
    "tools must be a list of objects"
)]
#[case::tool_item(
    JsonObject::from([(
        "tools".to_owned(),
        Json::List(vec![Json::Bool(true)]),
    )]),
    "tools must be a list of objects"
)]
fn project_refuses_wrong_types(#[case] fields: JsonObject, #[case] expected: &str) {
    assert_eq!(project(fields, None).unwrap_err().to_string(), expected);
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(String::new()))]
fn required_refuses_a_missing_model(#[case] model: Option<String>) {
    let input = MessagesTokenRouteInput {
        call_id: None,
        model,
        messages: vec![JsonObject::new()],
        tools: None,
        system: None,
    };
    assert_eq!(
        input.required().unwrap_err().to_string(),
        "model parameter is required"
    );
}

#[test]
fn required_refuses_empty_messages() {
    let input = MessagesTokenRouteInput {
        call_id: None,
        model: Some("gpt-4o".to_owned()),
        messages: Vec::new(),
        tools: None,
        system: None,
    };
    assert_eq!(
        input.required().unwrap_err().to_string(),
        "messages parameter is required"
    );
}

// the ProxyException branch maps the status and the extracted message into the Anthropic envelope
#[test]
fn proxy_exception_detail_maps_the_status_and_message() {
    let rate_limited =
        proxy_exception_detail(429, r#"{"message":"busy"}"#, ApiLimits::default()).unwrap();
    assert_eq!(
        to_string(&rate_limited).unwrap(),
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"busy"}}"#
    );
    let broken = proxy_exception_detail(500, "broken", ApiLimits::default()).unwrap();
    assert_eq!(
        to_string(&broken).unwrap(),
        r#"{"type":"error","error":{"type":"api_error","message":"broken"}}"#
    );
}
