#![cfg(test)]

use super::bindings::deployment;
use super::live_credentials::{catalog, chat, url_and_authorization};
use crate::compatible_providers::Compatible;
use crate::operation::OperationError;
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};
use rstest::rstest;

fn prepare(slug: &str, call: &Deployment) -> Result<PreparedRequest, OperationError> {
    let provider = Provider::Compatible(Compatible::from_slug(slug).unwrap());
    provider.prepare(&chat(&call.model), call, &catalog())
}

#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_API_KEY")]
#[case::aiml("aiml", "AIML_API_KEY")]
#[case::cerebras("cerebras", "CEREBRAS_API_KEY")]
#[case::galadriel("galadriel", "GALADRIEL_API_KEY")]
#[case::friendli("friendliai", "FRIENDLI_TOKEN")]
#[case::friendliai("friendliai", "FRIENDLIAI_API_KEY")]
#[case::deepinfra("deepinfra", "DEEPINFRA_API_KEY")]
#[case::empower("empower", "EMPOWER_API_KEY")]
#[case::github("github", "GITHUB_API_KEY")]
#[case::baseten("baseten", "BASETEN_API_KEY")]
#[case::json("publicai", "PUBLICAI_API_KEY")]
fn no_environment_missing_key(#[case] slug: &str, #[case] name: &str) {
    let call = deployment("", &[(name, "stale")], r#"{"model":"gpt-4o"}"#);
    assert!(matches!(
        prepare(slug, &call),
        Err(OperationError::MissingApiKey)
    ));
}

#[test]
fn no_environment_featherless() {
    let call = deployment(
        "",
        &[
            ("FEATHERLESS_AI_API_KEY", "stale"),
            ("FEATHERLESS_API_KEY", "alias"),
        ],
        r#"{"model":"gpt-4o"}"#,
    );
    let error = prepare("featherless_ai", &call).unwrap_err();
    assert!(error.to_string().contains("Missing Featherless AI API Key"));
}

#[rstest]
#[case::deepseek(
    "deepseek",
    "DEEPSEEK_API_BASE",
    "https://api.deepseek.com/beta/chat/completions"
)]
#[case::json(
    "publicai",
    "PUBLICAI_API_BASE",
    "https://api.publicai.co/v1/chat/completions"
)]
#[case::cerebras(
    "cerebras",
    "CEREBRAS_API_BASE",
    "https://api.cerebras.ai/v1/chat/completions"
)]
#[case::galadriel(
    "galadriel",
    "GALADRIEL_API_BASE",
    "https://api.galadriel.com/v1/chat/completions"
)]
#[case::aiml("aiml", "AIML_API_BASE", "https://api.aimlapi.com/v1/chat/completions")]
#[case::featherless(
    "featherless_ai",
    "FEATHERLESS_AI_API_BASE",
    "https://api.featherless.ai/v1/chat/completions"
)]
#[case::featherless_alias(
    "featherless_ai",
    "FEATHERLESS_API_BASE",
    "https://api.featherless.ai/v1/chat/completions"
)]
#[case::friendliai(
    "friendliai",
    "FRIENDLI_API_BASE",
    "https://api.friendli.ai/serverless/v1/chat/completions"
)]
fn no_environment_public_base(#[case] slug: &str, #[case] name: &str, #[case] expected: &str) {
    let mut call = deployment(
        "",
        &[(name, "https://stale.test")],
        r#"{"model":"gpt-4o","api_key":"passed"}"#,
    );
    call.api_base.clear();
    let (url, authorization) = url_and_authorization(&prepare(slug, &call).unwrap());
    assert_eq!(url, expected);
    assert_eq!(authorization, "Bearer passed");
}

#[test]
fn no_environment_datarobot() {
    let call = deployment(
        "",
        &[
            ("DATAROBOT_ENDPOINT", "https://stale.test"),
            ("DATAROBOT_API_TOKEN", "stale"),
        ],
        r#"{"model":"gpt-4o"}"#,
    );
    let (url, authorization) = url_and_authorization(&prepare("datarobot", &call).unwrap());
    assert_eq!(
        url,
        "https://app.datarobot.com/api/v2/genai/llmgw/chat/completions/"
    );
    assert_eq!(authorization, "Bearer fake-api-key");
}

#[test]
fn no_environment_clarifai() {
    let call = deployment(
        "",
        &[("CLARIFAI_API_KEY", "stale")],
        r#"{"model":"user.app.model"}"#,
    );
    let (url, authorization) = url_and_authorization(&prepare("clarifai", &call).unwrap());
    assert_eq!(
        url,
        "https://api.clarifai.com/v2/ext/openai/v1/chat/completions"
    );
    assert_eq!(authorization, "Bearer ");
}

#[test]
fn no_environment_passed() {
    let call = deployment(
        "",
        &[
            ("DEEPSEEK_API_BASE", "https://stale.test"),
            ("DEEPSEEK_API_KEY", "stale"),
        ],
        r#"{"model":"deepseek-chat","api_base":"https://passed.test/v1","api_key":"passed"}"#,
    );
    let (url, authorization) = url_and_authorization(&prepare("deepseek", &call).unwrap());
    assert_eq!(url, "https://passed.test/v1/chat/completions");
    assert_eq!(authorization, "Bearer passed");
}

#[rstest]
#[case::cerebras("cerebras", "CEREBRAS_API_KEY")]
#[case::friendliai("friendliai", "FRIENDLI_TOKEN")]
fn no_environment_global_key(#[case] slug: &str, #[case] name: &str) {
    let call = deployment(
        "litellm_settings: {api_key: shared}",
        &[(name, "stale")],
        r#"{"model":"gpt-4o"}"#,
    );
    let (_, authorization) = url_and_authorization(&prepare(slug, &call).unwrap());
    assert_eq!(authorization, "Bearer shared");
}
