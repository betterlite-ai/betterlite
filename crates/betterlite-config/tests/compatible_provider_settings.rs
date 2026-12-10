#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::compatible_provider_settings::{
    CompatibleIdentity, DEFAULT_COMETAPI_API_BASE, DEFAULT_COMPACTIFAI_API_BASE, Settings,
};
use secrecy::{ExposeSecret as _, SecretString};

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

fn secret(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

fn text(value: Option<&SecretString>) -> Option<String> {
    value.map(|secret| secret.expose_secret().to_owned())
}

fn key<'value>(value: Option<&'value SecretString>) -> Option<&'value str> {
    value.map(|secret| secret.expose_secret())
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
    assert_eq!(key(loaded.api_key.as_ref()), Some("sk-global"));
    assert_eq!(key(loaded.openai_like_key.as_ref()), Some("sk-like-global"));
    assert_eq!(key(loaded.cometapi_key.as_ref()), Some("sk-comet-global"));
    assert_eq!(key(loaded.gdc_key.as_ref()), Some("sk-gdc-global"));
    assert_eq!(loaded.gdc_api_base.as_deref(), Some("https://gdc.example"));
    assert_eq!(key(loaded.bytez_key.as_ref()), Some("sk-bytez-global"));
}

#[test]
fn reads_every_environment_alias() {
    let loaded = settings(
        "",
        &[
            ("COMETAPI_KEY", "sk-comet-env"),
            ("COMETAPI_API_BASE", "https://comet-env.example/v1"),
            ("COMPACTIFAI_API_KEY", "sk-compact"),
            ("GDC_API_KEY", "sk-gdc-env"),
            ("GDC_API_BASE", "https://gdc-env.example"),
            ("BYTEZ_API_KEY", "sk-bytez-env"),
            ("OPENAI_LIKE_API_BASE", "https://like-env.example/v1"),
            ("OPENAI_LIKE_API_KEY", "sk-like-env"),
        ],
    );
    assert_eq!(
        key(loaded.cometapi_credentials.api_key.as_ref()),
        Some("sk-comet-env")
    );
    assert_eq!(
        loaded.cometapi_api_base.as_deref(),
        Some("https://comet-env.example/v1")
    );
    assert_eq!(
        key(loaded.host_identity.compactifai_api_key.as_ref()),
        Some("sk-compact")
    );
    assert_eq!(
        key(loaded.gdc_api_key_environment.as_ref()),
        Some("sk-gdc-env")
    );
    assert_eq!(
        loaded.gdc_api_base_environment.as_deref(),
        Some("https://gdc-env.example")
    );
    assert_eq!(
        key(loaded.bytez_api_key_environment.as_ref()),
        Some("sk-bytez-env")
    );
    assert_eq!(
        loaded.openai_like.api_base.as_deref(),
        Some("https://like-env.example/v1")
    );
    assert_eq!(
        key(loaded.openai_like.api_key.as_ref()),
        Some("sk-like-env")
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
    let (base, api_key) = loaded.resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(base.as_deref(), Some("https://global.example/v1"));
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-comet-global"));

    let (base, api_key) = loaded.resolve_identity(
        CompatibleIdentity::Cometapi,
        Some("https://explicit.example/v1"),
        Some(&secret("sk-explicit")),
    );
    assert_eq!(base.as_deref(), Some("https://explicit.example/v1"));
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-explicit"));

    let (base, api_key) = settings("", &[("COMETAPI_KEY", "sk-comet-env")]).resolve_identity(
        CompatibleIdentity::Cometapi,
        None,
        None,
    );
    assert_eq!(base.as_deref(), Some(DEFAULT_COMETAPI_API_BASE));
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-comet-env"));

    let (base, api_key) =
        settings("", &[]).resolve_identity(CompatibleIdentity::Cometapi, None, None);
    assert_eq!(base.as_deref(), Some(DEFAULT_COMETAPI_API_BASE));
    assert!(api_key.is_none());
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
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-global"));
}

#[test]
fn compactifai_follows_the_dispatcher_chain() {
    let loaded = settings(
        LITELLM_GLOBALS,
        &[("COMPACTIFAI_API_KEY", "sk-compact-env")],
    );
    let (base, api_key) = loaded.resolve_identity(CompatibleIdentity::Compactifai, None, None);
    assert_eq!(base.as_deref(), Some(DEFAULT_COMPACTIFAI_API_BASE));
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-compact-env"));

    let (base, api_key) = loaded.resolve_identity(
        CompatibleIdentity::Compactifai,
        Some("https://explicit.example/v1"),
        None,
    );
    assert_eq!(base.as_deref(), Some("https://explicit.example/v1"));
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-compact-env"));

    let (_, api_key) = settings("litellm_settings:\n  api_key: sk-global\n", &[]).resolve_identity(
        CompatibleIdentity::Compactifai,
        None,
        None,
    );
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-global"));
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
    let (base, api_key) = loaded.resolve_identity(CompatibleIdentity::Gdc, None, None);
    assert_eq!(base.as_deref(), Some("https://gdc.example"));
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-gdc-global"));

    let (base, api_key) = settings(
        "",
        &[
            ("GDC_API_KEY", "sk-gdc-env"),
            ("GDC_API_BASE", "https://gdc-env.example"),
        ],
    )
    .resolve_identity(CompatibleIdentity::Gdc, None, None);
    assert_eq!(base.as_deref(), Some("https://gdc-env.example"));
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-gdc-env"));

    let (base, api_key) = settings("litellm_settings:\n  api_key: sk-global\n", &[])
        .resolve_identity(CompatibleIdentity::Gdc, None, None);
    assert_eq!(base, None);
    assert_eq!(text(api_key.as_ref()).as_deref(), Some("sk-global"));
}

#[test]
fn bytez_follows_the_dispatcher_chain() {
    let loaded = settings(
        "litellm_settings:\n  bytez_key: sk-bytez\n  api_key: sk-global\n",
        &[],
    );
    assert_eq!(
        text(
            loaded
                .resolve_identity(CompatibleIdentity::Bytez, None, None)
                .1
                .as_ref()
        )
        .as_deref(),
        Some("sk-bytez")
    );
    let loaded = settings(
        "litellm_settings:\n  api_key: sk-global\n",
        &[("BYTEZ_API_KEY", "sk-env")],
    );
    assert_eq!(
        text(
            loaded
                .resolve_identity(CompatibleIdentity::Bytez, None, None)
                .1
                .as_ref()
        )
        .as_deref(),
        Some("sk-env")
    );
    let loaded = settings("litellm_settings:\n  api_key: sk-global\n", &[]);
    assert_eq!(
        text(
            loaded
                .resolve_identity(CompatibleIdentity::Bytez, None, None)
                .1
                .as_ref()
        )
        .as_deref(),
        Some("sk-global")
    );
    let loaded = settings("", &[]);
    assert!(
        loaded
            .resolve_identity(CompatibleIdentity::Bytez, None, None)
            .1
            .is_none()
    );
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
        key(loaded.agent_hosts.gradient_ai_api_key.as_ref()),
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
