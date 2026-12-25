#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_anthropic::anthropic_capability_catalog::forced_tool::forced_tool_use_unsupported;
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use secrecy::ExposeSecret;

use super::{
    AnthropicBases, AnthropicRuntime, beta_config, environment, legacy_defaults, option_defaults,
    request_flags, settings,
};
use crate::live_catalog::LiveCatalog;
use crate::live_catalog::tests::{SWAPPED_MODEL, snapshot_from};

fn config(lookup: &[(&str, &str)], yaml: &str) -> Config {
    let environment: BTreeMap<String, String> = lookup
        .iter()
        .map(|(name, value)| (String::from(*name), String::from(*value)))
        .collect();
    ConfigLoader {
        lookup: environment,
    }
    .load(yaml)
    .expect("the test config loads")
}

#[test]
fn the_settings_read_the_anthropic_credential_environment() {
    let config = config(
        &[
            ("ANTHROPIC_API_KEY", "sk-anthropic"),
            ("ANTHROPIC_AUTH_TOKEN", "auth-token"),
            ("ANTHROPIC_BASE_URL", "https://anthropic.example"),
        ],
        "litellm_settings:\n  use_bearer_for_custom_base: true\n",
    );
    let settings = settings(&config);
    let api_key = settings
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    let auth_token = settings
        .auth_token
        .as_ref()
        .map(|token| token.expose_secret().to_owned());
    assert_eq!(api_key, Some(String::from("sk-anthropic")));
    assert_eq!(auth_token, Some(String::from("auth-token")));
    assert_eq!(settings.api_base, "https://anthropic.example");
    assert!(settings.use_bearer_for_custom_base);
    assert_eq!(
        settings.anthropic_version,
        AnthropicSettings::default().anthropic_version
    );
}

#[test]
fn the_credentials_read_the_sdk_settings() {
    let config = config(
        &[],
        "litellm_settings:\n  api_key: sk-global\n  api_base: https://global.example\n",
    );
    let credentials = GlobalCredentials::from(&config);
    let api_key = credentials
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    assert_eq!(api_key, Some(String::from("sk-global")));
    assert_eq!(
        credentials.api_base.as_deref(),
        Some("https://global.example")
    );
    assert!(credentials.xai_key.is_none());
}

#[test]
fn the_environment_holds_the_configured_variables() {
    let config = config(&[], "environment_variables:\n  REGION: eu\n");
    let environment = environment(&config);
    assert_eq!(
        environment,
        BTreeMap::from([(String::from("REGION"), String::from("eu"))])
    );
}

#[test]
fn the_option_defaults_read_the_option_values() {
    let config = config(
        &[],
        "litellm_settings:\n  max_tokens: 42\n  temperature: 0.25\n  top_k: 7\n  system: sys\n",
    );
    let defaults = option_defaults(&config.sections.anthropic_option_primitives.litellm_settings);
    assert_eq!(defaults.max_tokens, Some(42));
    assert_eq!(
        defaults
            .temperature
            .as_ref()
            .and_then(serde_json::Number::as_f64),
        Some(0.25_f64)
    );
    assert_eq!(defaults.top_k, Some(7));
    assert_eq!(defaults.system.as_deref(), Some("sys"));
}

#[test]
fn the_legacy_defaults_keep_the_raw_option_values() {
    let config = config(
        &[],
        "litellm_settings:\n  max_tokens_to_sample: 42\n  temperature: 0.25\n",
    );
    let legacy = legacy_defaults(&config);
    assert_eq!(legacy.max_tokens_to_sample, Some(42));
    assert_eq!(legacy.temperature, Some(0.25_f64));
}

#[test]
fn the_request_flags_read_the_config_booleans() {
    let configured = config(
        &[],
        "litellm_settings:\n  modify_params: true\n  disable_add_prefix_to_prompt: true\n",
    );
    let flags = request_flags(&configured);
    assert!(flags.modify_params);
    assert!(flags.disable_add_prefix_to_prompt);
    let unset = config(&[], "litellm_settings: {}\n");
    let fallbacks = request_flags(&unset);
    assert!(!fallbacks.modify_params);
    assert!(!fallbacks.disable_add_prefix_to_prompt);
}

fn runtime(catalogs: LiveCatalog) -> AnthropicRuntime {
    let config = config(&[], "litellm_settings: {}\n");
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the proxy policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    AnthropicRuntime::new(
        &config,
        &client,
        catalogs,
        Arc::new(beta_config(&config, &client)),
        Arc::new(config.sections.user_url_policy.clone()),
    )
    .expect("the runtime")
}

#[test]
fn the_runtime_debug_view_names_only_the_type() {
    let runtime = runtime(LiveCatalog::bundled_map(Arc::default()));
    assert_eq!(format!("{runtime:?}"), "AnthropicRuntime { .. }");
}

#[test]
fn anthropic_runtime_follows_a_swapped_cost_map() {
    let runtime = runtime(LiveCatalog::default());
    let before = runtime.catalogs.load();
    assert!(!forced_tool_use_unsupported(
        SWAPPED_MODEL,
        &before.sources(&runtime.patterns)
    ));
    let map = format!(
        r#"{{"{SWAPPED_MODEL}": {{"litellm_provider": "anthropic", "mode": "chat", "supports_forced_tool_use": false}}}}"#
    );
    runtime.catalogs.store.store(snapshot_from(&map));
    let after = runtime.catalogs.load();
    assert!(forced_tool_use_unsupported(
        SWAPPED_MODEL,
        &after.sources(&runtime.patterns)
    ));
}

// _complete_anthropic reads litellm.anthropic_key, then litellm.api_key, then ANTHROPIC_API_KEY
#[test]
fn the_bases_carry_the_litellm_anthropic_key() {
    let config = config(
        &[("ANTHROPIC_API_KEY", "sk-variable")],
        "litellm_settings:\n  anthropic_key: sk-setting\n  api_key: sk-global\n",
    );
    let bases = AnthropicBases::new(&config);
    assert_eq!(
        bases
            .globals
            .anthropic_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-setting")
    );
    assert_eq!(
        bases
            .globals
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-global")
    );
    assert_eq!(
        bases
            .environment
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-variable")
    );
}
