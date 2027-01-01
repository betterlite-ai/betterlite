#![cfg(test)]

use rstest::rstest;

use super::bindings::{deployment, prepare, prepared};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;

const CHAT: &str = r#"{"messages":[{"role":"user","content":"hi"}]}"#;
const KEYLESS: &str = r#"{"model":"gpt-4o"}"#;

fn sent(slug: &str, selected: &Deployment) -> (String, String) {
    let chat = prepare(slug, selected, CHAT);
    let authorization = chat.http.headers.get("authorization").unwrap();
    (
        chat.http.url.to_string(),
        authorization.to_str().unwrap().to_owned(),
    )
}

// the router attempt found no key, so prepare refuses the call instead of filling the config's startup copy
#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_API_KEY", "DEEPSEEK_API_BASE")]
#[case::aiml("aiml", "AIML_API_KEY", "AIML_API_BASE")]
#[case::cerebras("cerebras", "CEREBRAS_API_KEY", "CEREBRAS_API_BASE")]
#[case::galadriel("galadriel", "GALADRIEL_API_KEY", "GALADRIEL_API_BASE")]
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
