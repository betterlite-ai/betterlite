#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::compatible_provider_settings::{
    JsonProviderCredentials, Settings,
};
use betterlite_models::identity::provider_id::ProviderId;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

type KeyField = fn(&Settings) -> Option<&SecretString>;
type BaseField = fn(&Settings) -> Option<&str>;

fn settings(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load(source)
        .unwrap()
        .sections
        .compatible_provider_settings
}

#[rstest]
#[case::api_key("api_key", { let select: KeyField = |config| config.api_key.as_ref(); select })]
#[case::openai_like("openai_like_key", { let select: KeyField = |config| config.openai_like_key.as_ref(); select })]
#[case::cometapi("cometapi_key", { let select: KeyField = |config| config.cometapi_key.as_ref(); select })]
#[case::gdc("gdc_key", { let select: KeyField = |config| config.gdc_key.as_ref(); select })]
#[case::bytez("bytez_key", { let select: KeyField = |config| config.bytez_key.as_ref(); select })]
fn reads_every_litellm_global(
    #[case] name: &str,
    #[case] select: fn(&Settings) -> Option<&SecretString>,
) {
    let loaded = settings(
        &format!("litellm_settings:\n  {name}: configured-key\n"),
        &[],
    );
    assert_eq!(
        select(&loaded).map(SecretString::expose_secret),
        Some("configured-key")
    );
}

#[rstest]
#[case::openai_like("OPENAI_LIKE_API_KEY", { let select: KeyField = |config| config.openai_like.api_key.as_ref(); select })]
#[case::deepseek("DEEPSEEK_API_KEY", { let select: KeyField = |config| config.deepseek.api_key.as_ref(); select })]
#[case::heroku("HEROKU_API_KEY", { let select: KeyField = |config| config.agent_hosts.heroku_api_key.as_ref(); select })]
#[case::datarobot("DATAROBOT_API_TOKEN", { let select: KeyField = |config| config.host_identity.datarobot_api_token.as_ref(); select })]
#[case::inception("INCEPTION_API_KEY", { let select: KeyField = |config| config.agent_hosts.inception_api_key.as_ref(); select })]
#[case::gradient("GRADIENT_AI_API_KEY", { let select: KeyField = |config| config.agent_hosts.gradient_ai_api_key.as_ref(); select })]
#[case::hyperbolic("HYPERBOLIC_API_KEY", { let select: KeyField = |config| config.agent_hosts.hyperbolic_api_key.as_ref(); select })]
#[case::lambda("LAMBDA_API_KEY", { let select: KeyField = |config| config.agent_hosts.lambda_api_key.as_ref(); select })]
fn reads_key_aliases(#[case] name: &str, #[case] select: fn(&Settings) -> Option<&SecretString>) {
    let populated = settings("", &[(name, "environment-key")]);
    assert_eq!(
        select(&populated).map(SecretString::expose_secret),
        Some("environment-key")
    );
    let empty = settings("", &[(name, "")]);
    assert!(select(&empty).is_none());
    let absent = settings("", &[]);
    assert!(select(&absent).is_none());
}

#[rstest]
#[case::openai_like("OPENAI_LIKE_API_BASE", { let select: BaseField = |config| config.openai_like.api_base.as_deref(); select })]
#[case::deepseek("DEEPSEEK_API_BASE", { let select: BaseField = |config| config.deepseek.api_base.as_deref(); select })]
#[case::heroku("HEROKU_API_BASE", { let select: BaseField = |config| config.agent_hosts.heroku_api_base.as_deref(); select })]
#[case::datarobot("DATAROBOT_ENDPOINT", { let select: BaseField = |config| config.host_identity.datarobot_endpoint.as_deref(); select })]
#[case::inception("INCEPTION_API_BASE", { let select: BaseField = |config| config.agent_hosts.inception_api_base.as_deref(); select })]
#[case::gradient("GRADIENT_AI_AGENT_ENDPOINT", { let select: BaseField = |config| config.agent_hosts.gradient_ai_agent_endpoint.as_deref(); select })]
#[case::hyperbolic("HYPERBOLIC_API_BASE", { let select: BaseField = |config| config.agent_hosts.hyperbolic_api_base.as_deref(); select })]
#[case::lambda("LAMBDA_API_BASE", { let select: BaseField = |config| config.agent_hosts.lambda_api_base.as_deref(); select })]
fn reads_base_aliases(#[case] name: &str, #[case] select: fn(&Settings) -> Option<&str>) {
    let populated = settings("", &[(name, "https://environment.example")]);
    assert_eq!(select(&populated), Some("https://environment.example"));
    let empty = settings("", &[(name, "")]);
    assert!(select(&empty).is_none());
}

#[test]
fn resolves_json_descriptor_environment_fields() {
    let loaded = settings(
        "",
        &[
            ("PUBLICAI_API_BASE", "https://publicai.test/v1"),
            ("PUBLICAI_API_KEY", "environment-key"),
        ],
    );
    let JsonProviderCredentials {
        api_base: base,
        api_key: key,
    } = loaded.resolve_json_provider(ProviderId::Publicai, None, None);
    assert_eq!(base.as_deref(), Some("https://publicai.test/v1"));
    assert_eq!(
        key.as_ref().map(SecretString::expose_secret),
        Some("environment-key")
    );
}

#[test]
fn gradient_reads_the_global_base_before_the_context_base() {
    let loaded = settings(
        "litellm_settings:\n  api_base: https://global.example/v1\n",
        &[("GRADIENT_AI_AGENT_ENDPOINT", "https://agent.example")],
    );
    assert_eq!(
        loaded.api_base.as_deref(),
        Some("https://global.example/v1")
    );
    assert_eq!(
        loaded.agent_hosts.gradient_ai_agent_endpoint.as_deref(),
        Some("https://agent.example")
    );
}

#[test]
fn gdc_reads_the_project_settings_of_its_own_section() {
    let source = "model_list:\n  - model_name: gdc-gemini\n    litellm_params:\n      model: gdc/gemini-2.0-flash\n      vertex_project: call-project\n      vertex_location: call-location\nlitellm_settings:\n  vertex_project: global-project\n  vertex_location: global-location\n";
    let loaded = settings(source, &[]);
    let call = loaded.gdc.deployments.first().unwrap();
    assert_eq!(call.vertex_project.as_deref(), Some("call-project"));
    assert_eq!(call.vertex_location.as_deref(), Some("call-location"));
    assert_eq!(
        loaded.gdc.global.vertex_project.as_deref(),
        Some("global-project")
    );
    assert_eq!(
        loaded.gdc.global.vertex_location.as_deref(),
        Some("global-location")
    );
}

#[rstest]
#[case::explicit("https://explicit.test", "explicit-key")]
#[case::empty("", "")]
fn json_credentials_fall_through_empty_call_values(#[case] base: &str, #[case] key: &str) {
    let loaded = settings(
        "",
        &[
            ("PUBLICAI_API_BASE", "https://env.test"),
            ("PUBLICAI_API_KEY", "env-key"),
        ],
    );
    let explicit = SecretString::from(key.to_owned());
    let JsonProviderCredentials {
        api_base: resolved_base,
        api_key: resolved_key,
    } = loaded.resolve_json_provider(ProviderId::Publicai, Some(base), Some(&explicit));
    assert_eq!(
        resolved_base.as_deref(),
        Some(if base.is_empty() {
            "https://env.test"
        } else {
            base
        })
    );
    assert_eq!(
        resolved_key.as_ref().map(SecretString::expose_secret),
        Some(if key.is_empty() { "env-key" } else { key })
    );
}

#[test]
fn empty_environment_values_do_not_override_descriptor_defaults() {
    let loaded = settings(
        "",
        &[
            ("PUBLICAI_API_BASE", ""),
            ("PUBLICAI_API_KEY", ""),
            ("CEREBRAS_API_KEY", ""),
        ],
    );
    let JsonProviderCredentials {
        api_base: base,
        api_key: key,
    } = loaded.resolve_json_provider(ProviderId::Publicai, None, None);
    assert!(base.as_deref().is_some_and(|value| !value.is_empty()));
    assert!(key.is_none());
    assert!(!loaded.provider_environment.contains_key("CEREBRAS_API_KEY"));
}

#[test]
fn compatible_defaults_receive_loaded_environment() {
    let loaded = settings(
        "",
        &[
            ("CEREBRAS_API_KEY", "env-key"),
            ("FRIENDLI_API_BASE", "https://friendli.test"),
        ],
    );
    assert_eq!(
        loaded.provider_environment["CEREBRAS_API_KEY"].expose_secret(),
        "env-key"
    );
    assert_eq!(
        loaded.provider_environment["FRIENDLI_API_BASE"].expose_secret(),
        "https://friendli.test"
    );
}

#[test]
fn keeps_shared_leaf_settings_and_gdc_base() {
    let loaded = settings(
        "litellm_settings:\n  gdc_api_base: https://gdc.test\n",
        &[("OPENAI_LIKE_API_KEY", "embedding-key")],
    );
    assert_eq!(loaded.gdc_api_base.as_deref(), Some("https://gdc.test"));
    assert_eq!(
        loaded
            .compatible_embedding
            .openai_like
            .api_key
            .as_ref()
            .map(SecretString::expose_secret),
        Some("embedding-key")
    );
}
