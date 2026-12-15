#![cfg(test)]

use betterlite_models::controls::control_options::ControlOptions;
use indexmap::IndexMap;

use super::support;
use crate::openai_dispatch::OpenAi;
use crate::openai_dispatch::fixtures::answer::RecordedRequest;
use crate::operation::{ChatOperation, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;

const MODEL: &str = "gpt-4";
const MESSAGES: &str = r#"[{"role":"user","content":"hi"}]"#;

fn deployment() -> Deployment {
    let mut params = IndexMap::new();
    params.insert(String::from("model"), support::text_value(MODEL));
    params.insert(
        String::from("api_base"),
        support::text_value("http://127.0.0.1:9/v1"),
    );
    params.insert(
        String::from("api_key"),
        support::text_value("deployment-key"),
    );
    Deployment::from_params(params).expect("the deployment")
}

fn prepared(body: &str) -> RecordedRequest {
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from(MODEL),
        request: support::chat_request(body),
        control: ControlOptions::default(),
    }));
    let prepared: PreparedRequest = OpenAi
        .prepare(&operation, &deployment(), &support::composition().catalog)
        .expect("the chat prepares");
    RecordedRequest::of(&prepared).expect("a prepared chat request")
}

#[test]
fn chat_request_sends_the_extra_headers() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"extra_headers":{{"x-caller":"one","Authorization":"Bearer caller-key"}}}}"#
    );
    let sent = prepared(&body);
    assert_eq!(sent.header("x-caller"), Some("one"));
    assert_eq!(
        sent.header("authorization"),
        Some("Bearer caller-key"),
        "a caller Authorization replaces the deployment bearer"
    );
    assert_eq!(sent.header("accept"), Some("application/json"));
    let fields = support::body_fields(&sent.body);
    assert!(
        fields.get("extra_headers").is_none(),
        "extra_headers never reaches the body"
    );
}

#[test]
fn body_headers_key_goes_upstream_as_headers() {
    let body = format!(
        r#"{{"model":"{MODEL}","messages":{MESSAGES},"headers":{{"x-body":"body","x-shared":"from-headers"}},"extra_headers":{{"x-shared":"from-extra","x-extra":"extra"}}}}"#
    );
    let sent = prepared(&body);
    assert_eq!(sent.header("x-body"), Some("body"));
    assert_eq!(sent.header("x-shared"), Some("from-extra"));
    assert_eq!(sent.header("x-extra"), Some("extra"));
    let fields = support::body_fields(&sent.body);
    assert!(
        fields.get("headers").is_none(),
        "the headers map never reaches the body"
    );
    assert!(fields.get("extra_headers").is_none());
}
