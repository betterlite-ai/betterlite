#![cfg(test)]

use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;

use super::{NO_SETTINGS, body_of, catalog, deployment, header, http_of, server_runtime};
use crate::operation::{ChatOperation, OperationRequest};
use crate::provider::Provider;
use crate::self_hosted_dispatch::SelfHosted;

#[test]
fn hosted_vllm_chat_sends_the_extra_headers() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two"}}"#,
    )
    .expect("the chat request");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared call");
    let http = http_of(&prepared);
    assert_eq!(header(&http.headers, "x-body").as_deref(), Some("one"));
    assert_eq!(header(&http.headers, "x-shared").as_deref(), Some("extra"));
    assert_eq!(header(&http.headers, "x-extra").as_deref(), Some("two"));
    assert_eq!(
        header(&http.headers, "authorization").as_deref(),
        Some("Bearer sk-own")
    );
    let body = body_of(&prepared);
    assert!(!body.contains_key("headers"), "{body:?}");
    assert!(!body.contains_key("extra_headers"), "{body:?}");
}

#[test]
fn lm_studio_chat_keeps_the_caller_authorization_over_the_key() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","Authorization":"Bearer caller"}}"#,
    )
    .expect("the chat request");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Provider::SelfHosted(SelfHosted::LmStudio)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared call");
    let http = http_of(&prepared);
    assert_eq!(header(&http.headers, "x-body").as_deref(), Some("one"));
    assert_eq!(header(&http.headers, "x-shared").as_deref(), Some("extra"));
    assert_eq!(header(&http.headers, "x-extra").as_deref(), Some("two"));
    assert_eq!(
        header(&http.headers, "authorization").as_deref(),
        Some("Bearer caller"),
        "the SDK path keeps the caller's Authorization over the deployment key"
    );
    assert_eq!(
        header(&http.headers, "content-type").as_deref(),
        Some("application/json")
    );
    let body = body_of(&prepared);
    assert!(!body.contains_key("headers"), "{body:?}");
    assert!(!body.contains_key("extra_headers"), "{body:?}");
}
