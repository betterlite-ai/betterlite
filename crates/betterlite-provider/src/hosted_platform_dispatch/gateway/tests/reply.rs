#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use rstest::rstest;

use crate::operation::{ChatCompletion, OperationResult};
use crate::prepared::Upstream;
use crate::provider::Provider;

use super::{HostedPlatform, catalog, chat, deployment};

#[rstest]
#[case::reasoning_tokens_moved(
    r#"{"prompt_tokens":1,"completion_tokens":20,"total_tokens":21,"reasoning_tokens":4,"completion_tokens_details":{"image_tokens":3,"audio_tokens":2}}"#,
    r#"{"reasoning_tokens":4,"text_tokens":11,"image_tokens":3,"audio_tokens":2}"#
)]
#[case::no_extras(
    r#"{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}"#,
    "null"
)]
#[case::reasoning_details_preserved(
    r#"{"prompt_tokens":1,"completion_tokens":20,"total_tokens":21,"reasoning_tokens":4,"completion_tokens_details":{"reasoning_tokens":7,"text_tokens":9}}"#,
    r#"{"reasoning_tokens":7,"text_tokens":9}"#
)]
#[case::null_reasoning_details_filled(
    r#"{"prompt_tokens":1,"completion_tokens":5,"total_tokens":6,"reasoning_tokens":4,"completion_tokens_details":{"reasoning_tokens":null}}"#,
    r#"{"reasoning_tokens":4,"text_tokens":1}"#
)]
#[case::reasoning_at_limit(
    r#"{"prompt_tokens":1,"completion_tokens":4,"total_tokens":5,"reasoning_tokens":4}"#,
    r#"{"reasoning_tokens":4,"text_tokens":0}"#
)]
#[case::reasoning_above_limit(
    r#"{"prompt_tokens":1,"completion_tokens":3,"total_tokens":4,"reasoning_tokens":4}"#,
    r#"{"reasoning_tokens":4,"text_tokens":0}"#
)]
#[case::image_tokens_clamped(
    r#"{"prompt_tokens":1,"completion_tokens":5,"total_tokens":6,"reasoning_tokens":4,"completion_tokens_details":{"image_tokens":2}}"#,
    r#"{"reasoning_tokens":4,"text_tokens":0,"image_tokens":2}"#
)]
#[case::audio_tokens_clamped(
    r#"{"prompt_tokens":1,"completion_tokens":5,"total_tokens":6,"reasoning_tokens":4,"completion_tokens_details":{"audio_tokens":2}}"#,
    r#"{"reasoning_tokens":4,"text_tokens":0,"audio_tokens":2}"#
)]
#[case::zero_reasoning_tokens(
    r#"{"prompt_tokens":1,"completion_tokens":5,"total_tokens":6,"reasoning_tokens":0}"#,
    "null"
)]
fn answer_extras(#[case] usage: &str, #[case] expected_details: &str) {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap();
    let body = format!(
        r#"{{"id":"reply","object":"chat.completion","created":1,"model":"sonar","choices":[{{"index":0,"message":{{"role":"assistant","content":"answer"}},"finish_reason":"stop"}}],"usage":{usage}}}"#
    );
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: body.into_bytes(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    assert!(reply.extra.is_empty());
    assert!(reply.usage.passthrough.is_empty());
    assert_eq!(
        reply.usage.completion_tokens_details,
        serde_json::from_str::<Option<BTreeMap<String, Option<u64>>>>(expected_details).unwrap()
    );
}

// The shared message type writes the holder LiteLLM's plain-HTTP handlers leave out; docs/deviations/B10240.yaml records it.
#[rstest]
#[case::cloudflare(HostedPlatform::Cloudflare, "cf")]
#[case::together_ai(HostedPlatform::TogetherAi, "together")]
#[case::experimental_perplexity(HostedPlatform::Perplexity, "sonar")]
fn answer_message_carries_the_refusal_holder(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
) {
    let provider = Provider::HostedPlatform(platform);
    let deployment = if platform == HostedPlatform::Perplexity {
        super::experimental_deployment(model)
    } else {
        deployment(model, true)
    };
    let prepared = provider
        .prepare(&chat(model, false, ""), &deployment, &catalog())
        .unwrap();
    let body = format!(
        r#"{{"id":"reply","object":"chat.completion","created":1,"model":"{model}","choices":[{{"index":0,"message":{{"role":"assistant","content":"answer"}},"finish_reason":"stop"}}]}}"#
    );
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: body.into_bytes(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    let message = serde_json::to_string(&reply.choices[0].message).unwrap();
    assert!(
        message.contains(r#""provider_specific_fields":{"refusal":null}"#),
        "{message}"
    );
}

// Usage maps the ANTHROPIC and DEEPSEEK cache counts into prompt_tokens_details and still keeps them through setattr.
#[test]
fn cache_usage_counts_fill_prompt_token_details() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap();
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"id":"reply","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1,"total_tokens":11,"cache_read_input_tokens":6,"cache_creation_input_tokens":2}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    let details = reply.usage.prompt_tokens_details.as_ref().unwrap();
    assert_eq!(details.get("cached_tokens"), Some(&Some(6_u64)));
    assert_eq!(details.get("cache_write_tokens"), Some(&Some(2_u64)));
    assert_eq!(
        reply.usage.passthrough.get("cache_read_input_tokens"),
        Some(&serde_json::json!(6_u64))
    );
    assert_eq!(
        reply.usage.passthrough.get("cache_creation_input_tokens"),
        Some(&serde_json::json!(2_u64))
    );
}

// Usage maps DEEPSEEK's cache hit count into the same cached_tokens the ANTHROPIC key fills.
#[test]
fn prompt_cache_hit_tokens_fill_cached_tokens() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap();
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"id":"reply","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5,"prompt_cache_hit_tokens":2}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    let details = reply.usage.prompt_tokens_details.as_ref().unwrap();
    assert_eq!(details.get("cached_tokens"), Some(&Some(2_u64)));
    assert_eq!(
        reply.usage.passthrough.get("prompt_cache_hit_tokens"),
        Some(&serde_json::json!(2_u64))
    );
}

// server_tool_use and cost are Usage's own parameters, so a value that is present is kept and passes through.
#[test]
fn server_tool_use_and_cost_pass_through_when_present() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap();
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"id":"reply","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2,"server_tool_use":{"web_search_requests":3},"cost":0.5}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    let Some(server_tool_use) = reply.usage.passthrough.get("server_tool_use") else {
        panic!("server_tool_use passes through")
    };
    assert_eq!(
        server_tool_use.get("web_search_requests"),
        Some(&serde_json::json!(3_u64))
    );
    assert_eq!(
        reply.usage.passthrough.get("cost"),
        Some(&serde_json::json!(0.5_f64))
    );
}

// Usage keeps an unconsumed key even when it is null, and deletes only its own null parameters.
#[test]
fn a_null_unconsumed_usage_key_is_kept() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap();
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"id":"reply","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2,"custom_field":null,"server_tool_use":null,"cost":null}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    assert_eq!(
        reply.usage.passthrough.get("custom_field"),
        Some(&serde_json::json!(null))
    );
    assert!(!reply.usage.passthrough.contains_key("server_tool_use"));
    assert!(!reply.usage.passthrough.contains_key("cost"));
}
