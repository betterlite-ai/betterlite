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

#[rstest]
#[case::default_base(r#"{"model":"kimi"}"#)]
#[case::explicit_base(r#"{"model":"kimi-k2","api_base":"https://moonshot.test/v1"}"#)]
fn no_environment_global_key(#[case] params: &str) {
    let call = deployment(
        "litellm_settings: {api_key: shared}",
        &[("MOONSHOT_API_KEY", "stale")],
        params,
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
#[case::llama(
    "meta_llama",
    "LLAMA",
    "https://api.llama.com/compat/v1/chat/completions"
)]
#[case::novita("novita", "NOVITA", "https://api.novita.ai/v3/openai/chat/completions")]
#[case::nscale(
    "nscale",
    "NSCALE",
    "https://inference.api.nscale.com/v1/chat/completions"
)]
#[case::v0("v0", "V0", "https://api.v0.dev/v1/chat/completions")]
#[case::morph("morph", "MORPH", "https://api.morphllm.com/v1/chat/completions")]
#[case::sail("sail", "SAIL", "https://api.sailresearch.com/v1/chat/completions")]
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
