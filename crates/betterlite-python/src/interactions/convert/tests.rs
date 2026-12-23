#![cfg(test)]
use super::{Call, ErrorPayload};
use betterlite_sdk::call_wrapper::error::field_error;
use std::time::Duration;
#[test]
fn request_create() {
    let call: Call = serde_json::from_str(r#"{"model":"gemini/test","input":"hi","stream":false,"tools":[],"extra_headers":{"x-test":"a"},"timeout":1.5,"kwargs":{"vertex_project":"p"}}"#).unwrap();
    let request = call.create().unwrap();
    assert_eq!(request.model, Some("gemini/test"));
    assert_eq!(request.stream, Some(false));
    assert_eq!(request.tools.unwrap().len(), 0);
    assert_eq!(request.timeout, Some(Duration::from_millis(1500)));
    assert_eq!(request.extra_headers.get("x-test").unwrap(), "a");
    assert!(request.kwargs.contains_key("vertex_project"));
}
#[test]
fn error_fields() {
    let error = field_error("input","text");
    let payload = ErrorPayload::from(&error.class);
    assert_eq!(payload.kind, "BadRequestError");
    assert_eq!(payload.status_code, Some(400));
    assert!(payload.message.contains("input"));
}
