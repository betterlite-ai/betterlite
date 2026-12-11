#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::compatible_provider_settings::{
    CompatibleIdentity, JsonProviderCredentials, Settings,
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
#[case::cometapi("COMETAPI_KEY", { let select: KeyField = |config| config.cometapi_credentials.api_key.as_ref(); select })]
#[case::compactifai("COMPACTIFAI_API_KEY", { let select: KeyField = |config| config.host_identity.compactifai_api_key.as_ref(); select })]
#[case::gdc("GDC_API_KEY", { let select: KeyField = |config| config.gdc_api_key_environment.as_ref(); select })]
#[case::bytez("BYTEZ_API_KEY", { let select: KeyField = |config| config.bytez_api_key_environment.as_ref(); select })]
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
#[case::cometapi("COMETAPI_API_BASE", { let select: BaseField = |config| config.cometapi_api_base.as_deref(); select })]
#[case::gdc("GDC_API_BASE", { let select: BaseField = |config| config.gdc_api_base_environment.as_deref(); select })]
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

#[rstest]
#[case::cometapi(CompatibleIdentity::Cometapi, "cometapi_key", "COMETAPI_KEY")]
#[case::gdc(CompatibleIdentity::Gdc, "gdc_key", "GDC_API_KEY")]
#[case::bytez(CompatibleIdentity::Bytez, "bytez_key", "BYTEZ_API_KEY")]
fn dispatcher_key_precedence(
    #[case] identity: CompatibleIdentity,
    #[case] global: &str,
    #[case] alias: &str,
) {
    let configured = settings(
        &format!("litellm_settings:\n  {global}: configured-key\n  api_key: global-key\n"),
        &[(alias, "environment-key")],
    );
    let explicit = SecretString::from(String::from("explicit-key"));
    let (_, explicit_key) = configured.resolve_identity(identity, None, Some(&explicit));
    assert_eq!(
        explicit_key.as_ref().map(SecretString::expose_secret),
        Some("explicit-key")
    );
    let (_, configured_key) = configured.resolve_identity(identity, None, None);
    assert_eq!(
        configured_key.as_ref().map(SecretString::expose_secret),
        Some("configured-key")
    );
    let environment = settings(
        "litellm_settings:\n  api_key: global-key\n",
        &[(alias, "environment-key")],
    );
    let (_, environment_key) = environment.resolve_identity(identity, None, None);
    assert_eq!(
        environment_key.as_ref().map(SecretString::expose_secret),
        Some("environment-key")
    );
    let fallback = settings("litellm_settings:\n  api_key: global-key\n", &[]);
    let (_, global_key) = fallback.resolve_identity(identity, None, None);
    assert_eq!(
        global_key.as_ref().map(SecretString::expose_secret),
        Some("global-key")
    );
    let (_, absent) = settings("", &[]).resolve_identity(identity, None, None);
    assert!(absent.is_none());
}

#[test]
fn compactifai_follows_the_dispatcher_chain() {
    let loaded = settings(
        "litellm_settings:\n  api_key: global-key\n",
        &[("COMPACTIFAI_API_KEY", "environment-key")],
    );
    let explicit = SecretString::from(String::from("explicit-key"));
    let (base, key) = loaded.resolve_identity(
        CompatibleIdentity::Compactifai,
        Some("https://explicit.example"),
        Some(&explicit),
    );
    assert_eq!(base.as_deref(), Some("https://explicit.example"));
    assert_eq!(
        key.as_ref().map(SecretString::expose_secret),
        Some("explicit-key")
    );
    let (default_base, environment_key) =
        loaded.resolve_identity(CompatibleIdentity::Compactifai, None, None);
    assert_eq!(default_base.as_deref(), Some("https://api.compactif.ai/v1"));
    assert_eq!(
        environment_key.as_ref().map(SecretString::expose_secret),
        Some("environment-key")
    );
    let fallback = settings("litellm_settings:\n  api_key: global-key\n", &[]);
    let (_, global_key) = fallback.resolve_identity(CompatibleIdentity::Compactifai, None, None);
    assert_eq!(
        global_key.as_ref().map(SecretString::expose_secret),
        Some("global-key")
    );
}

#[rstest]
#[case::cometapi(
    CompatibleIdentity::Cometapi,
    "api_base",
    "COMETAPI_API_BASE",
    Some("https://api.cometapi.com/v1")
)]
#[case::gdc(CompatibleIdentity::Gdc, "gdc_api_base", "GDC_API_BASE", None)]
fn dispatcher_base_precedence(
    #[case] identity: CompatibleIdentity,
    #[case] global: &str,
    #[case] alias: &str,
    #[case] default_base: Option<&str>,
) {
    let loaded = settings(
        &format!("litellm_settings:\n  {global}: https://global.example\n"),
        &[(alias, "https://environment.example")],
    );
    let (explicit, _) = loaded.resolve_identity(identity, Some("https://explicit.example"), None);
    assert_eq!(explicit.as_deref(), Some("https://explicit.example"));
    let (configured, _) = loaded.resolve_identity(identity, None, None);
    assert_eq!(configured.as_deref(), Some("https://global.example"));
    let environment = settings("", &[(alias, "https://environment.example")]);
    let (environment_base, _) = environment.resolve_identity(identity, None, None);
    assert_eq!(
        environment_base.as_deref(),
        Some("https://environment.example")
    );
    let (absent, _) = settings("", &[]).resolve_identity(identity, None, None);
    assert_eq!(absent.as_deref(), default_base);
}

#[test]
fn cometapi_ignores_the_image_only_aliases() {
    let loaded = settings(
        "",
        &[
            ("COMETAPI_BASE_URL", "https://image.example"),
            ("COMETAPI_API_KEY", "image-key"),
        ],
    );
    let (base, key) = loaded.resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(base.as_deref(), Some("https://api.cometapi.com/v1"));
    assert!(key.is_none());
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
fn empty_global_values_fall_through_to_environment() {
    let loaded = settings(
        "litellm_settings:\n  cometapi_key: ''\n  api_base: ''\n",
        &[
            ("COMETAPI_KEY", "env-key"),
            ("COMETAPI_API_BASE", "https://env.test"),
        ],
    );
    let empty = SecretString::from(String::new());
    let (base, key) = loaded.resolve_identity(CompatibleIdentity::Cometapi, Some(""), Some(&empty));
    assert_eq!(base.as_deref(), Some("https://env.test"));
    assert_eq!(
        key.as_ref().map(SecretString::expose_secret),
        Some("env-key")
    );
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
