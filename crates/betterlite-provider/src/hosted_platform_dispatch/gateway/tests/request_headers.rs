#![cfg(test)]

use std::sync::Arc;

use betterlite_prompts::arguments::json::Object;
use rstest::rstest;

use super::{HostedPlatform, catalog, chat, routed_deployment};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;

#[test]
fn groq_chat_keeps_the_key_over_extra_headers() {
    let model = "llama-3.1-8b-instant";
    let (provider, entry) =
        routed_deployment(HostedPlatform::Groq, model, "https://groq.example/v1");
    let operation = chat(
        model,
        false,
        ",\"extra_headers\":{\"x-trace\":\"one\",\"Authorization\":\"Bearer caller\"}",
    );
    let prepared = provider
        .prepare(&operation, &entry, &catalog())
        .expect("the groq chat prepares");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted chat request");
    };
    assert_eq!(sent.chat.http.headers.get("x-trace").unwrap(), "one");
    assert_eq!(
        sent.chat.http.headers.get("authorization").unwrap(),
        "Bearer key",
        "the arm sets the deployment key over the caller's map"
    );
    let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
    assert!(body.get("extra_headers").is_none());
    assert!(body.get("headers").is_none());
}

const SUPPLIED_EXTRA: &str = ",\"headers\":{\"x-body\":\"one\",\"x-shared\":\"body\"},\"extra_headers\":{\"x-shared\":\"extra\",\"x-trace\":\"two\",\"Authorization\":\"Bearer caller\",\"content-type\":\"text/plain\"}";

fn experimental(entry: &mut Deployment) {
    Arc::get_mut(entry.regional.as_mut().unwrap())
        .unwrap()
        .hosted
        .experimental_handler = true;
}

#[rstest]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "meta/llama-3.1-8b-instruct")]
fn sdk_without_caller_headers_sends_the_route_key(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
) {
    let (provider, entry) = routed_deployment(platform, model, "https://hosted.example/v1");
    let operation = chat(model, false, "");
    let prepared = provider
        .prepare(&operation, &entry, &catalog())
        .expect("the hosted chat prepares");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted chat request");
    };
    let headers = &sent.chat.http.headers;
    assert_eq!(headers.get("authorization").unwrap(), "Bearer key");
    assert_eq!(headers.get("content-type").unwrap(), "application/json");
    assert_eq!(headers.get_all("content-type").iter().count(), 1);
}

#[rstest]
#[case::sdk_perplexity(HostedPlatform::Perplexity, "sonar", false, "Bearer caller")]
#[case::sdk_nvidia_nim(
    HostedPlatform::NvidiaNim,
    "meta/llama-3.1-8b-instruct",
    false,
    "Bearer caller"
)]
#[case::base_perplexity(HostedPlatform::Perplexity, "sonar", true, "Bearer key")]
#[case::base_nvidia_nim(
    HostedPlatform::NvidiaNim,
    "meta/llama-3.1-8b-instruct",
    true,
    "Bearer key"
)]
fn header_precedence_for_perplexity_and_nvidia(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
    #[case] base_handler: bool,
    #[case] authorization: &str,
) {
    let (provider, mut entry) = routed_deployment(platform, model, "https://hosted.example/v1");
    if base_handler {
        experimental(&mut entry);
    }
    let operation = chat(model, false, SUPPLIED_EXTRA);
    let prepared = provider
        .prepare(&operation, &entry, &catalog())
        .expect("the hosted chat prepares");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted chat request");
    };
    let headers = &sent.chat.http.headers;
    assert_eq!(headers.get("x-body").unwrap(), "one");
    assert_eq!(headers.get("x-shared").unwrap(), "extra");
    assert_eq!(headers.get("x-trace").unwrap(), "two");
    assert_eq!(headers.get("authorization").unwrap(), authorization);
    let content_types: Vec<&str> = headers
        .get_all("content-type")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    let expected = if base_handler {
        vec!["text/plain"]
    } else {
        vec!["application/json", "text/plain"]
    };
    assert_eq!(content_types, expected);
    let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
    assert!(!body.contains_key("headers") && !body.contains_key("extra_headers"));
}

#[rstest]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant", false)]
#[case::together(HostedPlatform::TogetherAi, "meta-llama/Llama-3-8b-chat-hf", false)]
#[case::perplexity(HostedPlatform::Perplexity, "sonar", true)]
#[case::nvidia(HostedPlatform::NvidiaNim, "meta/llama-3.1-8b-instruct", true)]
fn base_handler_keeps_lowercase_caller_authorization_beside_the_route_key(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
    #[case] base_handler: bool,
) {
    let (provider, mut entry) = routed_deployment(platform, model, "https://hosted.example/v1");
    if base_handler {
        experimental(&mut entry);
    }
    let operation = chat(
        model,
        false,
        ",\"headers\":{\"authorization\":\"Bearer caller-lower\"}",
    );
    let prepared = provider
        .prepare(&operation, &entry, &catalog())
        .expect("the hosted chat prepares");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted chat request");
    };
    let values: Vec<&str> = sent
        .chat
        .http
        .headers
        .get_all("authorization")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, vec!["Bearer caller-lower", "Bearer key"]);
}
