#![cfg(test)]

use super::super::fim::resolve;
use betterlite_config::loader::ConfigLoader;
use betterlite_openai::text_completion_transport::call::TextCompletionRequest;
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::explicit(
    Some("https://explicit.test/"),
    r#"{"api_base":"https://optional.test","base_url":"https://last.test"}"#,
    "https://explicit.test/fim",
    "api_base",
    false
)]
#[case::optional(
    None,
    r#"{"api_base":"https://optional.test","base_url":"https://last.test"}"#,
    "https://optional.test/fim",
    "base_url",
    false
)]
#[case::last(
    None,
    r#"{"base_url":"https://last.test/fim/"}"#,
    "https://last.test/fim",
    "",
    false
)]
#[case::default(None, "{}", "https://api.inceptionlabs.ai/v1/fim", "", true)]
#[case::empty_last(
    None,
    r#"{"base_url":""}"#,
    "https://api.inceptionlabs.ai/v1/fim",
    "",
    false
)]
fn fim_short_circuits_aliases_and_isolates_keys(
    #[case] base: Option<&str>,
    #[case] options: &str,
    #[case] endpoint: &str,
    #[case] remaining: &str,
    #[case] inherits: bool,
) {
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  inception_key: global-key\n")
    .unwrap();
    let mut request = TextCompletionRequest {
        model: Some(String::from("mercury")),
        messages: Some(Vec::new()),
        api_key: None,
        api_base: base.map(str::to_owned),
        timeout: 1.0_f64,
        organization: None,
        optional_params: serde_json::from_str(options).unwrap(),
        headers: None,
        acompletion: false,
    };
    resolve(
        &mut request,
        &loaded.sections.compatible_provider_settings.agent_hosts,
    )
    .unwrap();
    assert_eq!(request.api_base.as_deref(), Some(endpoint));
    assert_eq!(
        request
            .api_key
            .as_ref()
            .map(secrecy::ExposeSecret::expose_secret),
        inherits.then_some("global-key")
    );
    assert_eq!(
        request.optional_params.contains_key(remaining),
        !remaining.is_empty()
    );
}
