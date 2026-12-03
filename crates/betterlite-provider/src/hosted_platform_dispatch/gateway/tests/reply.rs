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

// The shared message type writes the holder LiteLLM's plain-HTTP handlers leave out; docs/deviations/B10240.yaml
// records the difference and the three oracle cases that ignore it.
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
