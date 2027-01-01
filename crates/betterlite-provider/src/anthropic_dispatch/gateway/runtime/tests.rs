#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_context::anthropic_catalog_lookup::exact_capability;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use rstest::rstest;
use secrecy::ExposeSecret;

use super::{
    AnthropicBases, CapabilityCatalogs, environment, legacy_defaults, option_defaults,
    request_flags,
};
use crate::anthropic_dispatch::native::tests::support::wire::Answer;
use crate::anthropic_dispatch::tests::gateway::support::{
    Harness, chat, environment_secrets, live_runtime, upstream,
};
use crate::operation::OperationError;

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

// the key, the token and the base are read per call, so only the bearer opt-in is kept from load
#[rstest]
#[case::opted_in("litellm_settings:\n  use_bearer_for_custom_base: true\n", true)]
#[case::default("litellm_settings: {}\n", false)]
fn the_bases_keep_the_bearer_opt_in(#[case] yaml: &str, #[case] expected: bool) {
    let bases = AnthropicBases::new(&config(&[], yaml));
    assert_eq!(bases.use_bearer_for_custom_base, expected);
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

#[test]
fn the_runtime_debug_view_names_only_the_type() {
    let config = config(&[], "litellm_settings: {}\n");
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the proxy policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    let catalog = Arc::new(CatalogStore::default());
    let secrets = environment_secrets(BTreeMap::new());
    let runtime = live_runtime(&config, &client, catalog, secrets);
    assert_eq!(format!("{runtime:?}"), "AnthropicRuntime { .. }");
}

// _complete_anthropic reads litellm.anthropic_key, then litellm.api_key; ANTHROPIC_API_KEY is read per call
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
}

#[tokio::test]
async fn anthropic_runtime_follows_a_swapped_cost_map() {
    let mut harness = Harness::start(vec![Answer {
        status: 200,
        content_type: "application/json",
        body: r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#.to_owned(),
    }]).await;
    let body =
        r#"{"model":"client","messages":[{"role":"user","content":"hello"}],"temperature":0}"#;
    upstream(&harness, chat(body)).await.unwrap();
    assert_eq!(harness.requests().await.len(), 1);
    let runtime = harness.deployment.anthropic.as_ref().unwrap();
    let updated = br#"{
        "claude-primary":{"aliases":["claude-3-haiku-20240307","claude-other"],"supports_sampling_params":false},
        "claude-other":{"supports_sampling_params":true}
    }"#;
    let snapshot = Arc::new(CatalogSnapshot {
        cost_map: Arc::new(ModelCostMap::parse(updated).unwrap()),
        catalog: Arc::new(ModelCatalog::parse(updated, UnknownFields::Warn).unwrap()),
        provenance: CatalogProvenance::default(),
    });
    runtime.catalog_store.store(Arc::clone(&snapshot));
    let raw = runtime.catalogs.current(&snapshot);
    assert_eq!(
        exact_capability(&raw, "claude-other", "supports_sampling_params").unwrap(),
        Some(true)
    );
    let Err(OperationError::Provider { response }) = upstream(&harness, chat(body)).await else {
        panic!("the new catalog must reject temperature zero")
    };
    assert_eq!(response.status, 400);
    assert!(
        String::from_utf8(response.body)
            .unwrap()
            .contains("temperature")
    );
}

#[test]
fn the_raw_catalog_is_reused_until_the_snapshot_changes() {
    let catalogs = CapabilityCatalogs::from(Arc::<CatalogSnapshot>::default());
    let raw =
        ModelCostMap::parse(br#"{"old":{"supports_sampling_params":false},"malformed":null}"#)
            .unwrap();
    let store = CatalogStore::from(Arc::new(CatalogSnapshot {
        cost_map: Arc::new(raw),
        catalog: Arc::default(),
        provenance: CatalogProvenance::default(),
    }));
    let first = catalogs.current(&store.load());
    assert!(Arc::ptr_eq(&first, &catalogs.current(&store.load())));
    exact_capability(&first, "malformed", "supports_sampling_params").unwrap_err();
    store.store(Arc::default());
    let current = catalogs.current(&store.load());
    assert!(current.is_empty());
    assert_eq!(
        exact_capability(&first, "old", "supports_sampling_params").unwrap(),
        Some(false)
    );
}

fn cost_snapshot(source: &[u8]) -> Arc<CatalogSnapshot> {
    Arc::new(CatalogSnapshot {
        cost_map: Arc::new(ModelCostMap::parse(source).unwrap()),
        catalog: Arc::new(ModelCatalog::parse(source, UnknownFields::Warn).unwrap()),
        provenance: CatalogProvenance::default(),
    })
}

// the Bedrock credentials stage reads runtime.map, the expanded map of the snapshot the runtime was built with (docs/deviations/B10413.yaml)
#[test]
fn the_build_time_map_keeps_the_first_snapshot_after_a_swap() {
    let config = config(&[], "litellm_settings: {}\n");
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the proxy policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    let first = cost_snapshot(br#"{"built":{"mode":"chat","aliases":["built-alias"]}}"#);
    let store = Arc::new(CatalogStore::from(first));
    let secrets = environment_secrets(BTreeMap::new());
    let runtime = live_runtime(&config, &client, Arc::clone(&store), secrets);
    store.store(cost_snapshot(br#"{"swapped":{"mode":"chat"}}"#));
    let keys: Vec<&str> = runtime.map.entries.keys().map(String::as_str).collect();
    assert_eq!(keys, ["built", "built-alias"]);
    let live = runtime.catalogs.model_cost(&store.load());
    assert!(live.map.entries.contains_key("swapped"));
}

const EXPANDED_KEYS: [&str; 8] = [
    "first",
    "second",
    "third",
    "sample_spec",
    "zeta",
    "shared",
    "alpha",
    "fallback_generalizations",
];

// LiteLLM's _finalize_model_cost_map: the generalization rules leave the map, aliases follow the canonical entries in declared order, a literal key or an earlier claim keeps its entry
#[test]
fn the_expanded_map_adds_each_uncontested_alias_once_per_snapshot() {
    let source = br#"{
        "first":{"mode":"chat","aliases":["zeta","second","sample_spec","shared"]},
        "second":{"mode":"embedding"},
        "third":{"mode":"completion","supports_sampling_params":false,"aliases":["shared","alpha","fallback_generalizations"]},
        "sample_spec":{},
        "fallback_generalizations":{"rules":[]}
    }"#;
    let snapshot = Arc::new(CatalogSnapshot {
        cost_map: Arc::new(ModelCostMap::parse(source).unwrap()),
        catalog: Arc::new(ModelCatalog::parse(source, UnknownFields::Warn).unwrap()),
        provenance: CatalogProvenance::default(),
    });
    let catalogs = CapabilityCatalogs::from(Arc::<CatalogSnapshot>::default());
    let expanded = catalogs.model_cost(&snapshot);
    assert!(Arc::ptr_eq(&expanded, &catalogs.model_cost(&snapshot)));
    let keys: Vec<&str> = expanded.map.entries.keys().map(String::as_str).collect();
    assert_eq!(keys, EXPANDED_KEYS);
    let entry = |name: &str| expanded.map.entries[name].get().to_owned();
    assert_eq!(entry("second"), snapshot.cost_map.entries["second"].get());
    assert_eq!(entry("sample_spec"), "{}");
    assert_eq!([entry("first"), entry("shared")], [r#"{"mode":"chat"}"#; 2]);
    let third = r#"{"mode":"completion","supports_sampling_params":false}"#;
    assert_eq!(
        [entry("alpha"), entry("fallback_generalizations")],
        [third; 2]
    );
    let raw = catalogs.current(&snapshot);
    assert!(raw.contains_key("zeta"));
    assert_eq!(
        exact_capability(&raw, "fallback_generalizations", "supports_sampling_params").unwrap(),
        Some(false)
    );
}
