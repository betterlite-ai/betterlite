#![cfg(test)]
use super::{Call, ErrorPayload, InteractionInput};
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use std::collections::BTreeMap;
use std::time::Duration;
#[test]
fn request_create() {
    let call: Call = serde_json::from_str(
        r#"{"model":"gemini/test","input":"hi","stream":false,"tools":[],
        "system_instruction":"concise",
        "background":false,"store":true,"environment":"remote",
        "previous_interaction_id":"i0","extra_body":{"a":1},
        "extra_headers":{"x-test":"a"},"timeout":1.5,"kwargs":{"vertex_project":"p"}}"#,
    )
    .unwrap();
    let request = call
        .create(RequestTimeout::resolve(&BTreeMap::<String, String>::new()).unwrap())
        .unwrap();
    assert_eq!(request.model, Some("gemini/test"));
    assert_eq!(
        request.input,
        Some(&InteractionInput::Text("hi".to_owned()))
    );
    assert_eq!(request.system_instruction, Some("concise"));
    assert_eq!(request.stream, Some(false));
    assert_eq!(request.background, Some(false));
    assert_eq!(request.store, Some(true));
    assert!(request.environment.is_some());
    assert_eq!(request.previous_interaction_id, Some("i0"));
    assert!(request.extra_body.unwrap().contains_key("a"));
    assert!(request.tools.unwrap().is_empty());
    assert_eq!(request.timeout, Some(Duration::from_millis(1500)));
    assert_eq!(request.extra_headers["x-test"], "a");
    assert!(request.kwargs.contains_key("vertex_project"));
}
#[test]
fn request_output_options() {
    let call: Call = serde_json::from_str(
        r#"{"generation_config":{"temperature":0},"response_modalities":["TEXT"],
        "response_format":{"type":"object"},"response_mime_type":"application/json"}"#,
    )
    .unwrap();
    let deadline = RequestTimeout::resolve(&BTreeMap::<String, String>::new()).unwrap();
    let request = call.create(deadline).unwrap();
    assert!(
        request
            .generation_config
            .unwrap()
            .contains_key("temperature")
    );
    assert_eq!(request.response_modalities.unwrap(), ["TEXT"]);
    assert!(request.response_format.unwrap().contains_key("type"));
    assert_eq!(request.response_mime_type, Some("application/json"));
}
#[test]
fn error_fields() {
    let error = ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::for_provider(
        "invalid input".to_owned(),
        Some("test".to_owned()),
        "gemini",
    )));
    let payload = ErrorPayload::from(&error);
    assert_eq!(payload.kind, "BadRequestError");
    assert_eq!(payload.llm_provider.as_deref(), Some("gemini"));
    assert_eq!(payload.model.as_deref(), Some("test"));
    assert_eq!(payload.status_code, Some(400));
    assert!(payload.message.contains("input"));
}

#[test]
fn request_item() {
    let call: Call = serde_json::from_str(
        r#"{"interaction_id":"abc",
        "extra_headers":{"x-test":"a"},"timeout":0,
        "custom_llm_provider":"vertex_ai","kwargs":{"vertex_location":"global"}}"#,
    )
    .unwrap();
    let request = call.get().unwrap();
    assert_eq!(request.interaction_id, "abc");
    assert_eq!(request.timeout, Some(Duration::ZERO));
    assert_eq!(request.custom_llm_provider, Some("vertex_ai"));
    assert!(request.kwargs.contains_key("vertex_location"));
    let deadline = RequestTimeout::resolve(&BTreeMap::<String, String>::new()).unwrap();
    let delete = call.lifecycle(deadline).unwrap();
    assert_eq!(delete.interaction_id, request.interaction_id);
    assert_eq!(delete.timeout, request.timeout);
    assert_eq!(delete.extra_headers["x-test"], "a");
    assert_eq!(delete.kwargs, request.kwargs);
    assert_eq!(delete.custom_llm_provider, request.custom_llm_provider);
    assert_eq!(delete.request_timeout, deadline);
}
#[test]
fn request_defaults() {
    let call: Call = serde_json::from_str("{}").unwrap();
    let deadline = RequestTimeout::resolve(&BTreeMap::<String, String>::new()).unwrap();
    let request = call.create(deadline).unwrap();
    assert_eq!(request.model, None);
    assert_eq!(request.agent, None);
    assert_eq!(request.stream, None);
    assert_eq!(request.timeout, None);
    assert_eq!(request.custom_llm_provider, None);
    assert_eq!(request.request_timeout, deadline);
    assert!(request.kwargs.is_empty());
}
#[test]
fn request_bad_timeout() {
    let call: Call = serde_json::from_str(r#"{"timeout":-1}"#).unwrap();
    let deadline = RequestTimeout::resolve(&BTreeMap::<String, String>::new()).unwrap();
    assert!(call.create(deadline).is_err());
    assert!(call.get().is_err());
    assert!(call.lifecycle(deadline).is_err());
}
