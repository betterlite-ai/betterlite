#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_prompts::arguments::json::Object;
use rstest::rstest;
use secrecy::SecretString;

use crate::hosted_platform_dispatch::call::CompletionCall;

use super::{HostedPlatform, wire_headers};

#[rstest]
#[case::absent(None, "Content-Type", "application/json")]
#[case::canonical(Some("Content-Type"), "Content-Type", "application/custom")]
#[case::lowercase(Some("content-type"), "content-type", "application/custom")]
fn chat_content_type(#[case] supplied: Option<&str>, #[case] name: &str, #[case] expected: &str) {
    let call = CompletionCall {
        model: String::from("sonar"),
        stream: Some(false),
        acompletion: true,
        api_base: None,
        api_key: None,
        custom_llm_provider: String::from("perplexity"),
        headers: supplied
            .map(|key| BTreeMap::from([(key.to_owned(), String::from("application/custom"))])),
        litellm_params: Object::new(),
        optional_params: Object::new(),
        messages: Vec::new(),
        timeout: Some(Duration::from_secs(10)),
        provider_config: None,
    };
    let headers = wire_headers(
        HostedPlatform::Perplexity,
        &call,
        &SecretString::from("key"),
        false,
    )
    .unwrap();
    assert_eq!(headers.len(), 2);
    assert_eq!(headers.get(name).map(String::as_str), Some(expected));
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer key")
    );
}
