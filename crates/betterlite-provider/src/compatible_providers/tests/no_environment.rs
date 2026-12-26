#![cfg(test)]

use rstest::rstest;

use super::bindings::{deployment, prepared};
use super::live_credentials::{catalog, chat, url_and_authorization};
use crate::compatible_providers::Compatible;
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};

const CHAT: &str = r#"{"messages":[{"role":"user","content":"hi"}]}"#;
const KEYLESS: &str = r#"{"model":"gpt-4o"}"#;

fn sent(slug: &str, selected: &Deployment) -> (String, String) {
    let provider = Provider::Compatible(Compatible::from_slug(slug).unwrap());
    let request = provider
        .prepare(&chat(&selected.model), selected, &catalog())
        .unwrap();
    url_and_authorization(&request)
}

// the router attempt found no key, so prepare refuses the call instead of filling the config's startup copy
#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_API_KEY", "DEEPSEEK_API_BASE")]
#[case::aiml("aiml", "AIML_API_KEY", "AIML_API_BASE")]
#[case::cerebras("cerebras", "CEREBRAS_API_KEY", "CEREBRAS_API_BASE")]
#[case::galadriel("galadriel", "GALADRIEL_API_KEY", "GALADRIEL_API_BASE")]
#[case::friendli("friendliai", "FRIENDLI_TOKEN", "FRIENDLI_API_BASE")]
#[case::friendliai("friendliai", "FRIENDLIAI_API_KEY", "FRIENDLI_API_BASE")]
#[case::deepinfra("deepinfra", "DEEPINFRA_API_KEY", "DEEPINFRA_API_BASE")]
#[case::empower("empower", "EMPOWER_API_KEY", "EMPOWER_API_BASE")]
#[case::github("github", "GITHUB_API_KEY", "GITHUB_API_BASE")]
#[case::baseten("baseten", "BASETEN_API_KEY", "BASETEN_API_BASE")]
#[case::json("publicai", "PUBLICAI_API_KEY", "PUBLICAI_API_BASE")]
fn no_environment_a_keyless_chat_is_refused(
    #[case] slug: &str,
    #[case] key: &str,
    #[case] base: &str,
) {
    let environment = [(key, "env-secret"), (base, "https://environment.test")];
    let selected = deployment("", &environment, KEYLESS);
    let result = prepared(slug, &selected, CHAT);
    assert!(matches!(result, Err(OperationError::MissingApiKey)));
}

#[test]
fn no_environment_a_keyless_featherless_chat_is_refused() {
    let environment = [
        ("FEATHERLESS_AI_API_KEY", "env-secret"),
        ("FEATHERLESS_API_KEY", "env-secret"),
    ];
    let selected = deployment("", &environment, KEYLESS);
    let Err(OperationError::Encode { source }) = prepared("featherless_ai", &selected, CHAT) else {
        panic!("a keyless Featherless chat is refused before transport");
    };
    assert!(
        source
            .to_string()
            .contains("Missing Featherless AI API Key")
    );
}

#[test]
fn no_environment_an_empty_deepseek_base_takes_the_public_one() {
    let environment = [("DEEPSEEK_API_BASE", "https://environment.test")];
    let params = r#"{"model":"deepseek-chat","api_key":"sk-deployment"}"#;
    let mut selected = deployment("", &environment, params);
    selected.api_base.clear();
    let (url, authorization) = sent("deepseek", &selected);
    assert_eq!(url, "https://api.deepseek.com/beta/chat/completions");
    assert_eq!(authorization, "Bearer sk-deployment");
}

#[test]
fn no_environment_datarobot_sends_the_fake_key_to_the_public_gateway() {
    let environment = [
        ("DATAROBOT_API_TOKEN", "env-token"),
        ("DATAROBOT_ENDPOINT", "https://tenant.example/api/v2"),
    ];
    let selected = deployment("", &environment, KEYLESS);
    let (url, authorization) = sent("datarobot", &selected);
    assert_eq!(
        url,
        "https://app.datarobot.com/api/v2/genai/llmgw/chat/completions/"
    );
    assert_eq!(authorization, "Bearer fake-api-key");
}

#[test]
fn no_environment_a_json_provider_sends_to_its_descriptor_base() {
    let environment = [
        ("PUBLICAI_API_BASE", "https://environment.test/v1"),
        ("PUBLICAI_API_KEY", "env-secret"),
    ];
    let params = r#"{"model":"gpt-4o","api_key":"sk-deployment"}"#;
    let selected = deployment("", &environment, params);
    let (url, authorization) = sent("publicai", &selected);
    assert_eq!(url, "https://api.publicai.co/v1/chat/completions");
    assert_eq!(authorization, "Bearer sk-deployment");
}

#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_API_KEY", "DEEPSEEK_API_BASE")]
#[case::publicai("publicai", "PUBLICAI_API_KEY", "PUBLICAI_API_BASE")]
#[case::featherless("featherless_ai", "FEATHERLESS_AI_API_KEY", "FEATHERLESS_AI_API_BASE")]
#[case::cerebras("cerebras", "CEREBRAS_API_KEY", "CEREBRAS_API_BASE")]
fn no_environment_a_named_key_and_base_are_sent_unchanged(
    #[case] slug: &str,
    #[case] key: &str,
    #[case] base: &str,
) {
    let environment = [(key, "env-secret"), (base, "https://environment.test")];
    let params =
        r#"{"model":"gpt-4o","api_key":"sk-deployment","api_base":"https://deployment.test/v1"}"#;
    let selected = deployment("", &environment, params);
    let (url, authorization) = sent(slug, &selected);
    assert_eq!(url, "https://deployment.test/v1/chat/completions");
    assert_eq!(authorization, "Bearer sk-deployment");
}

#[rstest]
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
    let (url, authorization) = sent(slug, &call);
    assert_eq!(url, expected);
    assert_eq!(authorization, "Bearer passed");
}

#[test]
fn no_environment_clarifai() {
    let call = deployment(
        "",
        &[("CLARIFAI_API_KEY", "stale")],
        r#"{"model":"user.app.model"}"#,
    );
    let (url, authorization) = sent("clarifai", &call);
    assert_eq!(
        url,
        "https://api.clarifai.com/v2/ext/openai/v1/chat/completions"
    );
    assert_eq!(authorization, "Bearer ");
}

#[rstest]
#[case::cerebras("cerebras", "CEREBRAS_API_KEY")]
#[case::friendliai("friendliai", "FRIENDLI_TOKEN")]
fn no_environment_global_key(#[case] slug: &str, #[case] name: &str) {
    let call = deployment(
        "litellm_settings: {api_key: shared}",
        &[(name, "stale")],
        KEYLESS,
    );
    let (_, authorization) = sent(slug, &call);
    assert_eq!(authorization, "Bearer shared");
}
