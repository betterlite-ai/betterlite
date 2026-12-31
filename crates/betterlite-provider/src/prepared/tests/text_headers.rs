#![cfg(test)]

use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{ChatOperation, OperationRequest, RequestKind};
use crate::prepared::body::headers::CallerHeaders as _;
use crate::prepared::{PreparedRequest, deployment::Deployment};
use crate::provider::Provider;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_openai::text_completion_request::CompletionRequest;
use http::HeaderMap;
use indexmap::IndexMap;
use rstest::rstest;
use std::collections::BTreeSet;
use std::sync::Arc;

pub(crate) fn private(chat: &ChatRequest) {
    let json = serde_json::to_string(chat).unwrap();
    clean(json.as_bytes());
    assert!(!json.contains("x-trace"));
}

pub(crate) fn clean(body: &[u8]) {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    assert!(!text.contains("cookie"));
    assert!(!text.contains("credential-sentinel"));
}

pub(crate) fn wire(headers: &HeaderMap, body: &[u8]) {
    assert_eq!(headers["x-trace"], "visible");
    assert_eq!(headers["cookie"], "credential-sentinel");
    assert!(headers["cookie"].is_sensitive());
    clean(body);
}

pub(crate) fn supplied(operation: &OperationRequest) -> TextHeaders {
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = operation.kind() else {
        panic!("expected chat")
    };
    for_chat(&chat.request)
}

pub(crate) fn for_chat(chat: &ChatRequest) -> TextHeaders {
    private(chat);
    from_text("openai")
}

pub(crate) fn attach(operation: &mut OperationRequest, headers: TextHeaders) {
    let (OperationRequest::Chat(chat) | OperationRequest::Stream(chat)) = operation else {
        panic!("expected chat")
    };
    chat.request.text_headers = Some(Arc::new(headers));
}

pub(crate) fn supply(operation: &mut OperationRequest) {
    let headers = supplied(operation);
    attach(operation, headers);
}

pub(crate) fn attach_chat(chat: &mut ChatRequest) {
    chat.text_headers = Some(Arc::new(for_chat(chat)));
}

fn from_text(slug: &str) -> TextHeaders {
    let text = CompletionRequest::parse(
        br#"{"prompt":"hi","extra_headers":{"x-trace":"visible","CoOkIe":"credential-sentinel"},"provider_specific_header":{"custom_llm_provider":"zai, empower","extra_headers":{"x-scope":"first","X-Scope":"second","Authorization":"Bearer caller"}}}"#,
    )
    .unwrap();
    TextHeaders::prepare(&text, &Params::new(), slug, None).unwrap()
}

pub(crate) fn chat(model: &str) -> OperationRequest {
    let request =
        ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
    OperationRequest::Chat(Box::new(ChatOperation {
        model: model.to_owned(),
        control: ControlOptions::default(),
        request,
    }))
}

pub(crate) fn target(model: &str) -> Deployment {
    let mut params = serde_json::from_str::<IndexMap<String, JsonValue>>(
        r#"{"api_base":"https://host.example/v1","api_key":"provider-key"}"#,
    )
    .unwrap();
    params.insert(String::from("model"), JsonValue::Text(model.to_owned()));
    Deployment::from_params(params).unwrap()
}

pub(crate) async fn prepare(
    slug: &str,
    mut target: Deployment,
    request: &OperationRequest,
) -> PreparedRequest {
    let provider = Provider::from_slug(slug, &Arc::default()).unwrap();
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let mut attached = request.clone();
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = request.kind() else {
        panic!("expected chat")
    };
    private(&chat.request);
    attach(&mut attached, from_text(slug));
    let prepared = provider.prepare_with_secrets(&attached, &mut target, &catalog);
    prepared.await.unwrap()
}

#[tokio::test]
async fn edenai_uses_caller_headers_before_provider_auth() {
    let OperationRequest::Chat(mut operation) = chat("openai/gpt-4o") else {
        panic!("expected chat")
    };
    operation.request.model = Some(String::from("openai/gpt-4o"));
    let request = OperationRequest::Chat(operation);
    let PreparedRequest::Chat(plan) = prepare("edenai", target("openai/gpt-4o"), &request).await
    else {
        panic!("expected EdenAI chat")
    };
    wire(&plan.http.headers, &plan.http.body);
    assert_eq!(plan.http.headers["authorization"], "Bearer provider-key");
}

#[rstest]
#[case::limit(61_439, true)]
#[case::exceeded(61_440, false)]
fn text_header_byte_budget(#[case] size: usize, #[case] accepted: bool) {
    let value = "a".repeat(size);
    let source = format!(r#"{{"prompt":"hi","extra_headers":{{"X":"{value}"}}}}"#);
    let request = CompletionRequest::parse(source.as_bytes()).unwrap();
    let result = TextHeaders::prepare(&request, &Params::new(), "openai", None);
    if accepted {
        assert_eq!(result.unwrap().merged.len(), 1);
    } else {
        let Err(error) = result else {
            panic!("oversized headers")
        };
        assert_eq!(error.status, 400);
        assert_eq!(error.error_type.as_deref(), Some("invalid_request_error"));
        assert_eq!(error.message, "the request headers exceed the size limit");
    }
}

#[test]
fn headers_belong_to_their_own_request() {
    let text=CompletionRequest::parse(br#"{"prompt":"hi","provider_specific_header":{"custom_llm_provider":"mistral","extra_headers":{"x-scope":"yes"}}}"#).unwrap();
    let direct = ChatRequest::parse(br#"{"messages":[],"headers":{"x-direct":"ok"}}"#).unwrap();
    let mut mistral = direct.clone();
    mistral.text_headers = Some(Arc::new(
        TextHeaders::prepare(&text, &Params::new(), "mistral", None).unwrap(),
    ));
    let mut openai = direct.clone();
    openai.text_headers = Some(Arc::new(
        TextHeaders::prepare(&text, &Params::new(), "openai", None).unwrap(),
    ));
    let entries = mistral.caller_entries().unwrap();
    assert_eq!(entries["x-scope"], "yes");
    assert!(!entries.contains_key("x-direct"));
    assert!(openai.caller_headers().unwrap().is_none());
    assert!(openai.caller_entries().unwrap().is_empty());
    assert_eq!(direct.caller_entries().unwrap()["x-direct"], "ok");
    assert_eq!(direct.caller_headers().unwrap().unwrap()["x-direct"], "ok");
    assert_eq!(mistral.caller_headers().unwrap().unwrap()["x-scope"], "yes");
    assert!(!serde_json::to_string(&mistral).unwrap().contains("x-scope"));
    assert_ne!(mistral, openai);
}

#[test]
fn explicit_empty_extra_overrides_absence() {
    let mut request =
        ChatRequest::parse(br#"{"messages":[],"headers":{"x-direct":"ok"}}"#).unwrap();
    let text = CompletionRequest::parse(br#"{"prompt":"hi","extra_headers":{}}"#).unwrap();
    let headers = TextHeaders::prepare(&text, &Params::new(), "openai", None).unwrap();
    request.text_headers = Some(Arc::new(headers));
    assert!(request.caller_headers().unwrap().unwrap().is_empty());
}

#[test]
fn malformed_values_fail_at_header_construction() {
    use crate::operation::OperationError;
    use crate::prepared::body::headers::openai_headers;
    let mut request = ChatRequest::parse(br#"{"messages":[]}"#).unwrap();
    let text =
        CompletionRequest::parse(br#"{"prompt":"hi","extra_headers":{"Cookie":"bad\nvalue"}}"#)
            .unwrap();
    let headers = TextHeaders::prepare(&text, &Params::new(), "openai", None).unwrap();
    request.text_headers = Some(Arc::new(headers));
    let error = openai_headers(&target("gpt-4"), Some(&request)).unwrap_err();
    let OperationError::InvalidHeader { name, .. } = error else {
        panic!("expected header error")
    };
    assert_eq!(name, "Cookie");
}

#[test]
fn self_hosted_keeps_resolved_entries() {
    use crate::prepared::body::headers::{HostedAuth, wire_headers};
    use betterlite_openai::request::HeaderEntries;
    let resolved = HeaderEntries::from([(String::from("x-trace"), String::from("resolved"))]);
    let deployment = target("hosted_vllm/model");
    let sent = wire_headers(&HostedAuth::Raw, &resolved, &deployment).unwrap();
    assert_eq!(sent["x-trace"], "resolved");
    assert!(!sent.contains_key("cookie"));
}
