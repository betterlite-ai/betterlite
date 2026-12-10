#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::compatible_provider_settings::{
    CompatibleIdentity, DEFAULT_COMETAPI_API_BASE, DEFAULT_COMPACTIFAI_API_BASE, Settings,
};
use betterlite_models::identity::provider_id::ProviderId;
use secrecy::{ExposeSecret, SecretString};

fn settings(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load(source)
        .expect("the config loads")
        .sections
        .compatible_provider_settings
}

const LITELLM_GLOBALS: &str = "\
litellm_settings:
  api_base: https://global.example/v1
  api_key: sk-global
  openai_like_key: sk-like-global
  cometapi_key: sk-comet-global
  gdc_key: sk-gdc-global
  gdc_api_base: https://gdc.example
  bytez_key: sk-bytez-global
";

#[test]
fn reads_every_litellm_global() {
    let loaded = settings(LITELLM_GLOBALS, &[]);
    assert_eq!(
        loaded.api_base.as_deref(),
        Some("https://global.example/v1")
    );
    assert_eq!(
        loaded.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-global")
    );
    assert_eq!(
        loaded
            .openai_like_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-like-global")
    );
    assert_eq!(
        loaded
            .cometapi_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-comet-global")
    );
    assert_eq!(
        loaded.gdc_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-gdc-global")
    );
    assert_eq!(loaded.gdc_api_base.as_deref(), Some("https://gdc.example"));
    assert_eq!(
        loaded.bytez_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-bytez-global")
    );
}

#[test]
fn reads_comet_compactifai_environment_aliases() {
    let loaded = settings(
        "",
        &[
            ("COMETAPI_KEY", "sk-comet-env"),
            ("COMETAPI_API_BASE", "https://comet-env.example/v1"),
            ("COMPACTIFAI_API_KEY", "sk-compact"),
        ],
    );
    assert_eq!(
        loaded
            .cometapi_credentials
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-comet-env")
    );
    assert_eq!(
        loaded.cometapi_api_base.as_deref(),
        Some("https://comet-env.example/v1")
    );
    assert_eq!(
        loaded
            .host_identity
            .compactifai_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-compact")
    );
}

#[test]
fn reads_gdc_and_bytez_environment_aliases() {
    let loaded = settings(
        "",
        &[
            ("GDC_API_KEY", "sk-gdc-env"),
            ("GDC_API_BASE", "https://gdc-env.example"),
            ("BYTEZ_API_KEY", "sk-bytez-env"),
        ],
    );
    assert_eq!(
        loaded
            .gdc_api_key_environment
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-gdc-env")
    );
    assert_eq!(
        loaded.gdc_api_base_environment.as_deref(),
        Some("https://gdc-env.example")
    );
    assert_eq!(
        loaded
            .bytez_api_key_environment
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-bytez-env")
    );
}

#[test]
fn reads_openai_like_environment_aliases() {
    let loaded = settings(
        "",
        &[
            ("OPENAI_LIKE_API_BASE", "https://like-env.example/v1"),
            ("OPENAI_LIKE_API_KEY", "sk-like-env"),
        ],
    );
    assert_eq!(
        loaded.openai_like.api_base.as_deref(),
        Some("https://like-env.example/v1")
    );
    assert_eq!(
        loaded
            .openai_like
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-like-env")
    );
}

#[test]
fn reads_deepseek_and_heroku_aliases() {
    let loaded = settings(
        "",
        &[
            ("DEEPSEEK_API_BASE", "https://deepseek.test/v1"),
            ("DEEPSEEK_API_KEY", "sk-deepseek"),
            ("HEROKU_API_BASE", "https://heroku.test/v1"),
            ("HEROKU_API_KEY", "sk-heroku"),
        ],
    );
    assert_eq!(
        loaded.deepseek.api_base.as_deref(),
        Some("https://deepseek.test/v1")
    );
    assert_eq!(
        loaded
            .deepseek
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-deepseek")
    );
    assert_eq!(
        loaded.agent_hosts.heroku_api_base.as_deref(),
        Some("https://heroku.test/v1")
    );
    assert_eq!(
        loaded
            .agent_hosts
            .heroku_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-heroku")
    );
}

#[test]
fn reads_datarobot_and_inception_aliases() {
    let loaded = settings(
        "",
        &[
            ("DATAROBOT_ENDPOINT", "https://datarobot.test/v1"),
            ("DATAROBOT_API_TOKEN", "sk-datarobot"),
            ("INCEPTION_API_BASE", "https://inception.test/v1"),
            ("INCEPTION_API_KEY", "sk-inception"),
        ],
    );
    assert_eq!(
        loaded.host_identity.datarobot_endpoint.as_deref(),
        Some("https://datarobot.test/v1")
    );
    assert_eq!(
        loaded
            .host_identity
            .datarobot_api_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-datarobot")
    );
    assert_eq!(
        loaded.agent_hosts.inception_api_base.as_deref(),
        Some("https://inception.test/v1")
    );
    assert_eq!(
        loaded
            .agent_hosts
            .inception_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-inception")
    );
}

#[test]
fn resolves_json_descriptor_environment_fields() {
    let loaded = settings(
        "",
        &[
            ("PUBLICAI_API_BASE", "https://publicai.test/v1"),
            ("PUBLICAI_API_KEY", "sk-publicai"),
        ],
    );
    let (api_base, api_key) = loaded.resolve_json_provider(ProviderId::Publicai, None, None);
    assert_eq!(api_base.as_deref(), Some("https://publicai.test/v1"));
    assert_eq!(
        api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-publicai")
    );
}

#[test]
fn empty_environment_values_count_as_unset() {
    let loaded = settings(
        "",
        &[
            ("COMETAPI_KEY", ""),
            ("COMETAPI_API_BASE", ""),
            ("COMPACTIFAI_API_KEY", ""),
            ("GDC_API_KEY", ""),
            ("GDC_API_BASE", ""),
            ("BYTEZ_API_KEY", ""),
        ],
    );
    assert!(loaded.cometapi_credentials.api_key.is_none());
    assert!(loaded.cometapi_api_base.is_none());
    assert!(loaded.host_identity.compactifai_api_key.is_none());
    assert!(loaded.gdc_api_key_environment.is_none());
    assert!(loaded.gdc_api_base_environment.is_none());
    assert!(loaded.bytez_api_key_environment.is_none());
}

#[test]
fn cometapi_follows_the_dispatcher_chain() {
    let loaded = settings(LITELLM_GLOBALS, &[("COMETAPI_KEY", "sk-comet-env")]);
    let (global_base, global_key) =
        loaded.resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(global_base.as_deref(), Some("https://global.example/v1"));
    assert_eq!(
        global_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-comet-global")
    );

    let (explicit_base, explicit_key) = loaded.resolve_identity(
        CompatibleIdentity::Cometapi,
        Some("https://explicit.example/v1"),
        Some(&SecretString::from(String::from("sk-explicit"))),
    );
    assert_eq!(
        explicit_base.as_deref(),
        Some("https://explicit.example/v1")
    );
    assert_eq!(
        explicit_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-explicit")
    );

    let (environment_base, environment_key) = settings("", &[("COMETAPI_KEY", "sk-comet-env")])
        .resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(environment_base.as_deref(), Some(DEFAULT_COMETAPI_API_BASE));
    assert_eq!(
        environment_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-comet-env")
    );

    let (default_base, default_key) =
        settings("", &[]).resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(default_base.as_deref(), Some(DEFAULT_COMETAPI_API_BASE));
    assert!(default_key.is_none());
}

#[test]
fn cometapi_ignores_the_image_only_aliases() {
    let loaded = settings(
        "",
        &[
            ("COMETAPI_BASE_URL", "https://image.example"),
            ("COMETAPI_API_KEY", "sk-image"),
        ],
    );
    let (base, api_key) = loaded.resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(base.as_deref(), Some(DEFAULT_COMETAPI_API_BASE));
    assert!(api_key.is_none());
}

#[test]
fn cometapi_litellm_api_key_comes_last() {
    let loaded = settings("litellm_settings:\n  api_key: sk-global\n", &[]);
    let (_, api_key) = loaded.resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(
        api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-global")
    );
}

#[test]
fn compactifai_follows_the_dispatcher_chain() {
    let loaded = settings(
        LITELLM_GLOBALS,
        &[("COMPACTIFAI_API_KEY", "sk-compact-env")],
    );
    let (environment_base, environment_key) =
        loaded.resolve_identity(CompatibleIdentity::Compactifai, None, None);
    assert_eq!(
        environment_base.as_deref(),
        Some(DEFAULT_COMPACTIFAI_API_BASE)
    );
    assert_eq!(
        environment_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-compact-env")
    );

    let (explicit_base, explicit_key) = loaded.resolve_identity(
        CompatibleIdentity::Compactifai,
        Some("https://explicit.example/v1"),
        None,
    );
    assert_eq!(
        explicit_base.as_deref(),
        Some("https://explicit.example/v1")
    );
    assert_eq!(
        explicit_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-compact-env")
    );

    let (_, global_key) = settings("litellm_settings:\n  api_key: sk-global\n", &[])
        .resolve_identity(CompatibleIdentity::Compactifai, None, None);
    assert_eq!(
        global_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-global")
    );
}

#[test]
fn gdc_follows_the_dispatcher_chain() {
    let loaded = settings(
        LITELLM_GLOBALS,
        &[
            ("GDC_API_KEY", "sk-gdc-env"),
            ("GDC_API_BASE", "https://gdc-env.example"),
        ],
    );
    let (configured_base, configured_key) =
        loaded.resolve_identity(CompatibleIdentity::Gdc, None, None);
    assert_eq!(configured_base.as_deref(), Some("https://gdc.example"));
    assert_eq!(
        configured_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-gdc-global")
    );

    let (environment_base, environment_key) = settings(
        "",
        &[
            ("GDC_API_KEY", "sk-gdc-env"),
            ("GDC_API_BASE", "https://gdc-env.example"),
        ],
    )
    .resolve_identity(CompatibleIdentity::Gdc, None, None);
    assert_eq!(environment_base.as_deref(), Some("https://gdc-env.example"));
    assert_eq!(
        environment_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-gdc-env")
    );

    let (keyless_base, global_key) = settings("litellm_settings:\n  api_key: sk-global\n", &[])
        .resolve_identity(CompatibleIdentity::Gdc, None, None);
    assert_eq!(keyless_base, None);
    assert_eq!(
        global_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-global")
    );
}

#[test]
fn bytez_uses_the_configured_key_before_the_global_key() {
    let loaded = settings(
        "litellm_settings:\n  bytez_key: sk-bytez\n  api_key: sk-global\n",
        &[],
    );
    let (_, configured_key) = loaded.resolve_identity(CompatibleIdentity::Bytez, None, None);
    assert_eq!(
        configured_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-bytez")
    );
}

#[test]
fn bytez_uses_the_environment_key_before_the_global_key() {
    let loaded = settings(
        "litellm_settings:\n  api_key: sk-global\n",
        &[("BYTEZ_API_KEY", "sk-env")],
    );
    let (_, environment_key) = loaded.resolve_identity(CompatibleIdentity::Bytez, None, None);
    assert_eq!(
        environment_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-env")
    );
}

#[test]
fn bytez_uses_global_key_as_its_last_fallback() {
    let loaded = settings("litellm_settings:\n  api_key: sk-global\n", &[]);
    let (_, global_key) = loaded.resolve_identity(CompatibleIdentity::Bytez, None, None);
    assert_eq!(
        global_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-global")
    );
}

#[test]
fn bytez_without_a_configured_key_has_no_fallback() {
    let loaded = settings("", &[]);
    let (_, api_key) = loaded.resolve_identity(CompatibleIdentity::Bytez, None, None);
    assert!(api_key.is_none());
}

#[test]
fn gradient_reads_the_global_base_before_the_context_base() {
    let loaded = settings(
        "litellm_settings:\n  api_base: https://global.example/v1\n",
        &[
            ("GRADIENT_AI_AGENT_ENDPOINT", "https://agent.example"),
            ("GRADIENT_AI_API_KEY", "sk-gradient"),
        ],
    );
    assert_eq!(
        loaded.api_base.as_deref(),
        Some("https://global.example/v1")
    );
    assert_eq!(
        loaded.agent_hosts.gradient_ai_agent_endpoint.as_deref(),
        Some("https://agent.example")
    );
    assert_eq!(
        loaded
            .agent_hosts
            .gradient_ai_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-gradient")
    );
}

#[test]
fn gdc_reads_the_project_settings_of_its_own_section() {
    let source = "\
model_list:
  - model_name: gdc-gemini
    litellm_params:
      model: gdc/gemini-2.0-flash
      vertex_project: call-project
      vertex_location: call-location
litellm_settings:
  vertex_project: global-project
  vertex_location: global-location
";
    let loaded = settings(source, &[]);
    assert_eq!(
        loaded
            .gdc
            .deployments
            .first()
            .and_then(|call| call.vertex_project.as_deref()),
        Some("call-project")
    );
    assert_eq!(
        loaded.gdc.global.vertex_project.as_deref(),
        Some("global-project")
    );
    assert_eq!(
        loaded
            .gdc
            .deployments
            .first()
            .and_then(|call| call.vertex_location.as_deref()),
        Some("call-location")
    );
}
