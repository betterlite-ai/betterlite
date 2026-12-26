#![cfg(test)]

use super::deployment;
use crate::compatible_providers::Compatible;
use crate::compatible_providers::tests::live_credentials::{catalog, chat};
use crate::operation::OperationError;
use crate::prepared::PreparedRequest;
use crate::provider::{Adapter as _, Provider};
use rstest::rstest;

#[rstest]
#[case::moonshot("moonshot", "MOONSHOT_API_KEY")]
#[case::zai("zai", "ZAI_API_KEY")]
fn no_environment_missing_key(#[case] slug: &str, #[case] variable: &str) {
    let call = deployment("", &[(variable, "stale")], r#"{"model":"test-model"}"#);
    let provider = Provider::Compatible(Compatible::from_slug(slug).unwrap());
    let result = provider.prepare(&chat(&call.model), &call, &catalog());
    assert!(matches!(result, Err(OperationError::MissingApiKey)));
}

#[test]
fn no_environment_global_key() {
    let call = deployment(
        "litellm_settings: {api_key: shared}",
        &[("MOONSHOT_API_KEY", "stale")],
        r#"{"model":"kimi"}"#,
    );
    let provider = Provider::Compatible(Compatible::from_slug("moonshot").unwrap());
    let prepared = provider
        .prepare(&chat(&call.model), &call, &catalog())
        .unwrap();
    let PreparedRequest::Chat(sent) = prepared else {
        panic!("expected a moonshot chat")
    };
    assert_eq!(sent.http.headers["authorization"], "Bearer shared");
}

#[rstest]
#[case::nebius("nebius", "NEBIUS", "https://api.studio.nebius.ai/v1/chat/completions")]
#[case::sambanova(
    "sambanova",
    "SAMBANOVA",
    "https://api.sambanova.ai/v1/chat/completions"
)]
#[case::wandb("wandb", "WANDB", "https://api.inference.wandb.ai/v1/chat/completions")]
fn no_environment_chat_defaults(#[case] slug: &str, #[case] prefix: &str, #[case] expected: &str) {
    let call = deployment(
        "litellm_settings: {openai_key: shared}",
        &[
            (&format!("{prefix}_API_KEY"), "stale"),
            (&format!("{prefix}_API_BASE"), "https://stale.test"),
        ],
        r#"{"model":"test-model"}"#,
    );
    let provider = Provider::Compatible(Compatible::from_slug(slug).unwrap());
    let prepared = provider
        .prepare(&chat(&call.model), &call, &catalog())
        .unwrap();
    let PreparedRequest::Chat(sent) = prepared else {
        panic!("expected a chat")
    };
    assert_eq!(sent.http.headers["authorization"], "Bearer shared");
    assert_eq!(sent.http.url.as_str(), expected);
}
