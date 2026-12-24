use betterlite_models::identity::provider_id::ProviderId;
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::super::TRANSFORMS;
use super::super::catalog::{CompletionRoute, route_for};
use super::{catalog, executor, unsupported};
use crate::text_completion_request::CompletionRequest;
use crate::text_completion_transport::error::TransformError;
use crate::together_ai_completion::TogetherCompletionError;

const TOGETHER_MODEL: &str = "together_ai/meta-llama/Llama-3.3-70B-Instruct-Turbo";
const FIREWORKS_MODEL: &str = "fireworks_ai/llama-v3p1-8b-instruct";

#[rstest]
#[case::together(
    TOGETHER_MODEL,
    CompletionRoute::Text {
        model: String::from("meta-llama/Llama-3.3-70B-Instruct-Turbo"),
        provider: ProviderId::TogetherAi,
    }
)]
#[case::fireworks(
    FIREWORKS_MODEL,
    CompletionRoute::Text {
        model: String::from("llama-v3p1-8b-instruct"),
        provider: ProviderId::FireworksAi,
    }
)]
#[case::groq_stays_on_chat(
    "groq/llama-3.1-8b-instant",
    CompletionRoute::Unsupported {
        provider: String::from("groq/llama-3.1-8b-instant"),
    }
)]
fn hosted_text_routes(#[case] model: &str, #[case] expected: CompletionRoute) {
    assert_eq!(route_for(&unsupported(model), &catalog()), expected);
}

#[rstest]
#[case::together(
    CompletionRoute::Text {
        model: String::from("m"),
        provider: ProviderId::TogetherAi,
    },
    ProviderId::TogetherAi
)]
#[case::chat(
    CompletionRoute::Chat {
        model: String::from("gpt-4o"),
    },
    ProviderId::TextCompletionOpenai
)]
#[case::unsupported(
    CompletionRoute::Unsupported {
        provider: String::from("codestral/x"),
    },
    ProviderId::TextCompletionOpenai
)]
fn the_chat_bridge_keeps_the_openai_text_config(
    #[case] route: CompletionRoute,
    #[case] expected: ProviderId,
) {
    assert_eq!(route.text_provider(), expected);
}

// the provider body the route's slot builds from the request text_transport produced
async fn hosted_body(model: &str, body: &str) -> Result<Map<String, Value>, TransformError> {
    let executor = executor();
    let deployment = unsupported(model);
    let request = CompletionRequest::parse(body.as_bytes()).expect("completion request");
    let built = executor
        .text_transport(&deployment, &request, false)
        .await
        .expect("transport request");
    let transform = TRANSFORMS.selected(executor.route(&deployment).await.text_provider());
    transform(
        built.model.as_deref().expect("model"),
        built.messages.as_deref().expect("messages"),
        built.optional_params,
    )
}

#[rstest]
#[case::together_prompt(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello"}"#,
    json!({"model": "meta-llama/Llama-3.3-70B-Instruct-Turbo", "prompt": "hello"})
)]
#[case::together_keeps_guided_json(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_json":{"type":"object"}}"#,
    json!({
        "model": "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        "prompt": "hello",
        "extra_body": {"guided_json": {"type": "object"}},
    })
)]
#[case::together_drops_a_null_guided_param(
    TOGETHER_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_choice":null}"#,
    json!({"model": "meta-llama/Llama-3.3-70B-Instruct-Turbo", "prompt": "hello"})
)]
#[case::fireworks_translates_guided_json(
    FIREWORKS_MODEL,
    r#"{"model":"hosted","prompt":"hello","guided_json":{"type":"object"}}"#,
    json!({
        "model": "accounts/fireworks/models/llama-v3p1-8b-instruct",
        "prompt": "hello",
        "extra_body": {"response_format": {
            "type": "json_schema",
            "json_schema": {"name": "response", "schema": {"type": "object"}},
        }},
    })
)]
#[tokio::test]
async fn hosted_text_bodies(#[case] model: &str, #[case] body: &str, #[case] expected: Value) {
    let sent = hosted_body(model, body).await.expect("provider body");
    assert_eq!(Value::Object(sent), expected);
}

#[tokio::test]
async fn together_refuses_token_prompts() {
    let refused = hosted_body(TOGETHER_MODEL, r#"{"model":"hosted","prompt":[1,2]}"#)
        .await
        .expect_err("token prompt");
    assert!(matches!(
        refused,
        TransformError::Together(TogetherCompletionError::Integers)
    ));
    assert_eq!(
        refused.to_string(),
        "TogetherAI does not support integers as input"
    );
}
