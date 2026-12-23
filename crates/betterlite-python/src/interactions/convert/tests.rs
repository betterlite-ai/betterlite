#![cfg(test)]
use super::{Call, ErrorPayload};
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use std::collections::BTreeMap;
use std::time::Duration;
#[test]
fn request_create() {
    let call: Call = serde_json::from_str(r#"{"model":"gemini/test","input":"hi","stream":false,"tools":[],"extra_headers":{"x-test":"a"},"timeout":1.5,"kwargs":{"vertex_project":"p"}}"#).unwrap();
    let request = call
        .create(RequestTimeout::resolve(&BTreeMap::<String, String>::new()).unwrap())
        .unwrap();
    assert_eq!(request.model, Some("gemini/test"));
    assert_eq!(request.stream, Some(false));
    assert!(request.tools.unwrap().is_empty());
    assert_eq!(request.timeout, Some(Duration::from_millis(1500)));
    assert_eq!(request.extra_headers.get("x-test").unwrap(), "a");
    assert!(request.kwargs.contains_key("vertex_project"));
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
