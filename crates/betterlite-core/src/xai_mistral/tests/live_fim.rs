#![cfg(test)]

use super::{
    BTreeMap, CompletionRequest, ConfigLoader, Duration, SecretString, Settings,
    TextCompletionCallInput, deployment, fim, fim_prompts, fim_server, finish_server,
    proxied_client,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    answer, environment_only, managed, reads, recording,
};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;

const KEY: &str = "CODESTRAL_API_KEY";
const WIRE: &str = r#"{"id":"cmpl-fixed","created":42,"choices":[{"index":0,"message":{"content":"hi"},"finish_reason":"stop"}]}"#;

async fn sent(passed: Option<&str>, settings: &Settings, secrets: &LiveSecrets) -> String {
    let (server, url) = fim_server("200 OK", &[("content-type", "application/json")], WIRE);
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = url;
    target.api_key = passed.map(SecretString::from);
    let input = CompletionRequest::parse(br#"{"prompt":"before"}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
        logging: None,
    };
    fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (settings, secrets),
    )
    .await
    .unwrap();
    finish_server(server).await.head
}

#[tokio::test]
async fn live_fim_rotates_the_manager_key_between_requests() {
    let reader = recording(&[(KEY, "first")]);
    let secrets = managed(&reader, &[KEY], &[(KEY, "stale")]);
    let settings = Settings::default();
    let first = sent(None, &settings, &secrets).await;
    assert!(first.contains("Bearer first"));
    answer(&reader, KEY, "second");
    let second = sent(None, &settings, &secrets).await;
    assert!(second.contains("Bearer second"));
    assert_eq!(reads(&reader), [KEY, KEY]);
}

#[rstest]
#[case::passed(Some("passed"), "Bearer passed")]
#[case::configured(None, "Bearer configured")]
#[tokio::test]
async fn live_fim_configured_keys_skip_the_manager(
    #[case] passed: Option<&str>,
    #[case] expected: &str,
) {
    let reader = recording(&[(KEY, "unused")]);
    let secrets = managed(&reader, &[KEY], &[]);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings: {api_key: configured, api_base: 'https://global.example/fim'}")
    .unwrap();
    let settings = config.sections.codestral_credentials;
    assert_eq!(
        settings.global_base.as_deref(),
        Some("https://global.example/fim")
    );
    assert!(sent(passed, &settings, &secrets).await.contains(expected));
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::boolean(&[(KEY, "true")], Some("internal_server_error"), "the secret CODESTRAL_API_KEY is a boolean where a text value belongs")]
#[case::empty(&[(KEY, "")], None, "no Codestral API key is set")]
#[case::missing(&[], None, "no Codestral API key is set")]
#[tokio::test]
async fn live_fim_rejects_invalid_keys_without_echoing_them(
    #[case] values: &[(&str, &str)],
    #[case] error_type: Option<&str>,
    #[case] message: &str,
) {
    let secrets = environment_only(values);
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_key = None;
    let input = CompletionRequest::parse(br#"{"prompt":"before"}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
        logging: None,
    };
    let Err(error) = fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &secrets),
    )
    .await
    else {
        panic!("expected a secret read failure")
    };
    assert_eq!(error.status, 500);
    assert_eq!(error.error_type.as_deref(), error_type);
    assert!(error.param.is_none());
    assert_eq!(error.message, message);
}
