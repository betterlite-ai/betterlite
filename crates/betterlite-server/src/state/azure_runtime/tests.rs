#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::azure_endpoints::AZURE_DEFAULT_API_VERSION;
use betterlite_config::types::Config;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{Slot, build};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::shared::Shared;

fn load(source: &str, environment: &BTreeMap<String, String>) -> Config {
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .expect("config")
}

fn in_memory(config: &Config) -> Shared {
    let executor =
        chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).expect("executor");
    shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("shared")
}

// the proxy sets each litellm_settings key as a litellm global, and the adapter reads those before the environment
#[test]
fn the_azure_slot_reads_the_litellm_settings_globals() {
    let config = load(
        "litellm_settings: {api_base: 'https://settings.example', api_version: '2024-10-21', api_key: settings-key, azure_key: settings-azure-key, headers: {x-gateway: gateway-value}}\n",
        &BTreeMap::new(),
    );
    let composition = build(&config);
    let globals = &composition.globals;
    assert_eq!(
        globals.api_base.as_deref(),
        Some("https://settings.example")
    );
    assert_eq!(globals.api_version.as_deref(), Some("2024-10-21"));
    assert_eq!(
        globals
            .api_key
            .as_ref()
            .expect("the settings api key")
            .expose_secret(),
        "settings-key"
    );
    assert_eq!(
        globals
            .azure_key
            .as_ref()
            .expect("the settings azure key")
            .expose_secret(),
        "settings-azure-key"
    );
    assert_eq!(
        globals
            .headers
            .as_ref()
            .and_then(|headers| headers.get("x-gateway"))
            .map(String::as_str),
        Some("gateway-value")
    );
}

// the azure_ai adapter reads its two names from the startup map, and the Azure names stay out of it for the per-call read
#[rstest]
#[case::foundry_api_base("AZURE_AI_API_BASE", "https://foundry.example")]
#[case::foundry_api_key("AZURE_AI_API_KEY", "foundry-key")]
fn the_azure_slot_carries_the_startup_environment(#[case] name: &str, #[case] expected: &str) {
    let environment = BTreeMap::from([
        (
            String::from("AZURE_API_KEY"),
            String::from("environment-key"),
        ),
        (
            String::from("AZURE_AI_API_BASE"),
            String::from("https://foundry.example"),
        ),
        (
            String::from("AZURE_AI_API_KEY"),
            String::from("foundry-key"),
        ),
    ]);
    let config = load("", &environment);
    let composition = build(&config);
    assert_eq!(
        composition.secret(name).expect(name).expose_secret(),
        expected,
        "{name}"
    );
    assert!(composition.secret("AZURE_API_KEY").is_none());
}

// the slot holds the one reader Shared holds, so a reload of the manager or the live map reaches the next Azure call
#[tokio::test]
async fn the_azure_slot_reads_through_the_shared_live_secrets() {
    let config = load("", &BTreeMap::new());
    let shared = in_memory(&config);
    let slot = Slot::new(&config, &shared);
    let live = slot
        .composition
        .live_secrets
        .as_ref()
        .expect("the slot's live reader");
    assert!(Arc::ptr_eq(&live.lookup, &shared.live_secrets.lookup));
    assert!(Arc::ptr_eq(
        &live.environment,
        &shared.live_secrets.environment
    ));
}

// AZURE_DEFAULT_API_VERSION stays with the endpoints section, which already resolved the key and its default
#[test]
fn the_azure_slot_takes_the_default_api_version_from_the_endpoints_section() {
    let configured = load(
        "litellm_settings: {AZURE_DEFAULT_API_VERSION: '2025-04-01-preview'}\n",
        &BTreeMap::new(),
    );
    assert_eq!(
        build(&configured)
            .globals
            .azure_default_api_version
            .as_deref(),
        Some("2025-04-01-preview")
    );
    let defaults = load("", &BTreeMap::new());
    assert_eq!(
        build(&defaults)
            .globals
            .azure_default_api_version
            .as_deref(),
        Some(AZURE_DEFAULT_API_VERSION)
    );
}
