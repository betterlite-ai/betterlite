#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::compatible_provider_settings::Settings;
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
#[case::heroku("HEROKU_API_KEY", { let select: KeyField = |config| config.agent_hosts.heroku_api_key.as_ref(); select })]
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
#[case::heroku("HEROKU_API_BASE", { let select: BaseField = |config| config.agent_hosts.heroku_api_base.as_deref(); select })]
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

#[test]
fn keeps_the_gdc_base() {
    let loaded = settings("litellm_settings:\n  gdc_api_base: https://gdc.test\n", &[]);
    assert_eq!(loaded.gdc_api_base.as_deref(), Some("https://gdc.test"));
}

#[rstest]
#[case::global_drop_params("true", true)]
#[case::global_keep_params("false", false)]
fn compatible_providers(#[case] value: &str, #[case] expected: bool) {
    let source = format!("litellm_settings: {{drop_params: {value}}}");
    let loaded = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let sections = loaded.sections;
    assert_eq!(sections.hosted_chat_settings.drop_params, expected);
    assert_eq!(
        sections
            .compatible_provider_settings
            .hosted_chat
            .drop_params,
        expected
    );
    assert_eq!(sections.compatible_providers_m_z.drop_params, expected);
}
