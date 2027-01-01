use std::collections::BTreeMap;

use betterlite_anthropic::request::BillingHeader;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{NoCapabilities, environment_of, fixture, secret_key};
use crate::api::anthropic_beta_filter::Headers;
use crate::json_messages_policy::JsonMessagesPolicy;
use crate::messages_host_binding::MessagesHostConfig;

const CACHED_MESSAGES: &str = r#"[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]"#;

fn cortecs() -> MessagesHostConfig {
    let registry = JSONProviderRegistry::load();
    let descriptor = registry.get("cortecs").unwrap().clone();
    MessagesHostConfig::Json(Box::new(JsonMessagesPolicy { descriptor }))
}

const fn generic(cache_control_ttl: bool) -> MessagesHostConfig {
    MessagesHostConfig::OpenAiLike { cache_control_ttl }
}

#[test]
fn the_json_tail_names_its_class_slug_and_billing_strip() {
    let config = cortecs();
    assert_eq!(config.class_name(), "JSONProviderAnthropicMessagesConfig");
    assert_eq!(config.provider(), ProviderId::Cortecs);
    assert_eq!(config.billing_header(), BillingHeader::Strip);
    assert!(!config.filters_beta_headers());
}

#[test]
fn the_generic_pass_through_keeps_anthropic_and_the_billing_block() {
    let config = generic(false);
    assert_eq!(config.class_name(), "OpenAILikeAnthropicMessagesConfig");
    assert_eq!(config.provider(), ProviderId::Anthropic);
    assert_eq!(config.billing_header(), BillingHeader::Keep);
    assert!(!config.filters_beta_headers());
}

#[rstest]
#[case::descriptor_default(&[], None, "https://api.cortecs.ai/v1/messages")]
#[case::declared_variable(
    &[("CORTECS_API_BASE", "https://cortecs.env.example/v1")],
    None,
    "https://cortecs.env.example/v1/messages"
)]
#[case::caller_base_first(
    &[("CORTECS_API_BASE", "https://cortecs.env.example/v1")],
    Some("https://caller.example"),
    "https://caller.example/v1/messages"
)]
fn the_json_tail_completes_the_descriptor_url(
    #[case] pairs: &[(&str, &str)],
    #[case] api_base: Option<&str>,
    #[case] expected: &str,
) {
    let fixture = fixture(environment_of(pairs));
    assert_eq!(
        cortecs().complete_url(&fixture.call(), api_base).unwrap(),
        expected
    );
}

#[test]
fn the_json_tail_reads_the_descriptor_key_variable() {
    let fixture = fixture(environment_of(&[("CORTECS_API_KEY", "cortecs-env-key")]));
    let config = cortecs();
    let prepared = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap();
    assert_eq!(
        prepared.headers.get("authorization").map(String::as_str),
        Some("Bearer cortecs-env-key")
    );
    assert_eq!(
        prepared
            .headers
            .get("anthropic-version")
            .map(String::as_str),
        Some("2023-06-01")
    );
    let key = config.api_key(&fixture.call()).unwrap().unwrap();
    assert_eq!(key.expose_secret(), "cortecs-env-key");
}

#[test]
fn the_generic_pass_through_needs_the_caller_base() {
    let fixture = fixture(BTreeMap::new());
    let config = generic(false);
    let error = config.complete_url(&fixture.call(), None).unwrap_err();
    assert_eq!(error.class_name(), "BadRequestError");
    assert_eq!(
        config
            .complete_url(&fixture.call(), Some("https://vllm.example/v1"))
            .unwrap(),
        "https://vllm.example/v1/messages"
    );
}

#[test]
fn the_generic_pass_through_sends_the_caller_key_as_given() {
    let mut fixture = fixture(environment_of(&[("CORTECS_API_KEY", "never-read")]));
    fixture.hosts.global_api_key = Some(secret_key("global-key"));
    fixture.api_key = Some(secret_key("caller-key"));
    let config = generic(false);
    let prepared = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap();
    assert_eq!(
        prepared.headers.get("authorization").map(String::as_str),
        Some("Bearer caller-key")
    );
    let key = config.api_key(&fixture.call()).unwrap().unwrap();
    assert_eq!(key.expose_secret(), "caller-key");
    fixture.api_key = None;
    assert!(config.api_key(&fixture.call()).unwrap().is_none());
}

#[rstest]
#[case::deployment_opts_in(true, true)]
#[case::hints_reduced(false, false)]
#[tokio::test]
async fn the_generic_pass_through_keeps_the_ttl_only_when_asked(
    #[case] cache_control_ttl: bool,
    #[case] keeps_ttl: bool,
) {
    let mut fixture = fixture(BTreeMap::new());
    fixture.messages = serde_json::from_str::<Vec<Json>>(CACHED_MESSAGES).unwrap();
    let body = generic(cache_control_ttl)
        .transform_request(&mut NoCapabilities, &fixture.call())
        .await
        .unwrap();
    let text = serde_json::to_string(&body).unwrap();
    assert_eq!(text.contains(r#""ttl":"1h""#), keeps_ttl);
}
