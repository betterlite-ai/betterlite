#![cfg(test)]

use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{ChatOperation, OperationRequest, RequestKind};
use crate::prepared::TextHeaders;
use crate::prepared::{PreparedRequest, deployment::Deployment};
use crate::provider::Provider;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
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
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = request.kind() else {
        panic!("expected chat")
    };
    private(&chat.request);
    from_text(slug)
        .scope(provider.prepare_with_secrets(request, &mut target, &catalog))
        .await
        .unwrap()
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

#[tokio::test]
async fn headers_live_only_for_the_polled_attempt() {
    use crate::prepared::body::headers::CallerHeaders as _;
    use opentelemetry::{Context, context::FutureExt as _};
    let text=CompletionRequest::parse(br#"{"prompt":"hi","provider_specific_header":{"custom_llm_provider":"mistral","extra_headers":{"x-scope":"yes"}}}"#).unwrap();
    let request = ChatRequest::parse(br#"{"messages":[],"headers":{"x-direct":"ok"}}"#).unwrap();
    let first = TextHeaders::prepare(&text, &Params::new(), "mistral", None).unwrap();
    let second = TextHeaders::prepare(&text, &Params::new(), "openai", None).unwrap();
    let (saved, retained) = first
        .scope(async {
            assert_eq!(request.caller_entries().unwrap()["x-scope"], "yes");
            second
                .scope(async {
                    tokio::task::yield_now().await;
                    assert!(request.caller_headers().unwrap().is_none());
                })
                .await;
            assert_eq!(request.caller_headers().unwrap().unwrap()["x-scope"], "yes");
            (Context::current(), TextHeaders::current().unwrap())
        })
        .await;
    assert!(retained.merged.contains_key("x-scope"));
    assert_eq!(request.caller_entries().unwrap()["x-direct"], "ok");
    async {
        assert!(TextHeaders::current().is_none());
        assert_eq!(request.caller_headers().unwrap().unwrap()["x-direct"], "ok");
    }
    .with_context(saved)
    .await;
}

#[tokio::test]
async fn explicit_empty_extra_overrides_absence() {
    use crate::prepared::body::headers::CallerHeaders as _;
    let request = ChatRequest::parse(br#"{"messages":[]}"#).unwrap();
    let text = CompletionRequest::parse(br#"{"prompt":"hi","extra_headers":{}}"#).unwrap();
    let headers = TextHeaders::prepare(&text, &Params::new(), "openai", None).unwrap();
    headers
        .scope(async {
            assert!(request.caller_headers().unwrap().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn malformed_values_fail_at_header_construction() {
    use crate::operation::OperationError;
    use crate::prepared::body::headers::openai_headers;
    let request = ChatRequest::parse(br#"{"messages":[]}"#).unwrap();
    let text =
        CompletionRequest::parse(br#"{"prompt":"hi","extra_headers":{"Cookie":"bad\nvalue"}}"#)
            .unwrap();
    let headers = TextHeaders::prepare(&text, &Params::new(), "openai", None).unwrap();
    let error = headers
        .scope(async { openai_headers(&target("gpt-4"), Some(&request)).unwrap_err() })
        .await;
    let OperationError::InvalidHeader { name, .. } = error else {
        panic!("expected header error")
    };
    assert_eq!(name, "Cookie");
}

#[tokio::test]
async fn self_hosted_keeps_resolved_entries_in_a_text_scope() {
    use crate::prepared::body::headers::{HostedAuth, wire_headers};
    use betterlite_openai::request::HeaderEntries;
    let resolved = HeaderEntries::from([(String::from("x-trace"), String::from("resolved"))]);
    let deployment = target("hosted_vllm/model");
    from_text("hosted_vllm")
        .scope(async {
            let sent = wire_headers(&HostedAuth::Raw, &resolved, &deployment).unwrap();
            assert_eq!(sent["x-trace"], "resolved");
            assert!(!sent.contains_key("cookie"));
        })
        .await;
}

#[tokio::test]
async fn edenai_authentication_and_header_fallback() {
    use crate::prepared::body::headers::{HostedAuth, wire_headers};
    use betterlite_openai::request::HeaderEntries;
    let defaults = HeaderEntries::from([(String::from("x-default"), String::from("global"))]);
    let deployment = target("openai/seller");
    let keyed = HostedAuth::Keyed(deployment.api_key.as_ref());
    let request=CompletionRequest::parse(br#"{"prompt":"hi","headers":{"Authorization":"Bearer caller","authorization":"Bearer other","x-trace":"explicit"}}"#).unwrap();
    let headers = TextHeaders::prepare(&request, &Params::new(), "edenai", None).unwrap();
    headers
        .scope(async {
            let sent = wire_headers(&keyed, &defaults, &deployment).unwrap();
            assert_eq!(sent["x-trace"], "explicit");
            assert!(!sent.contains_key("x-default"));
            assert_eq!(sent["authorization"], "Bearer provider-key");
            assert_eq!(sent.get_all("authorization").iter().count(), 1);
            let unkeyed = wire_headers(&HostedAuth::Keyed(None), &defaults, &deployment).unwrap();
            assert_eq!(unkeyed.get_all("authorization").iter().count(), 2);
        })
        .await;
    let empty = CompletionRequest::parse(br#"{"prompt":"hi"}"#).unwrap();
    let fallback = TextHeaders::prepare(&empty, &Params::new(), "edenai", None).unwrap();
    fallback
        .scope(async {
            let sent = wire_headers(&keyed, &defaults, &deployment).unwrap();
            assert_eq!(sent["x-default"], "global");
        })
        .await;
}
