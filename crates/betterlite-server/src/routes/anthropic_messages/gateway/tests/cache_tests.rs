#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook as _, CacheControlRequest,
};
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::cache::GatewayCache;
use super::load;

const ENABLED: &str = "litellm_settings:\n  enable_anthropic_prompt_caching: true\n";
const ONE_HOUR: &str = "  anthropic_prompt_caching_ttl: \"1h\"\n";

#[test]
fn the_prompt_caching_flag_comes_from_the_environment_the_gateway_reads() {
    let enabled = ConfigLoader {
        lookup: BTreeMap::from([(
            "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING".to_owned(),
            "true".to_owned(),
        )]),
    }
    .load("")
    .unwrap();
    assert!(marks_of(&gateway_cache(&enabled).0).contains("cache_control"));
    assert!(!marks_of(&gateway_cache(&load("")).0).contains("cache_control"));
}

#[rstest]
#[case::a_yaml_true(ENABLED, true)]
#[case::a_yaml_string_true(
    "litellm_settings:\n  enable_anthropic_prompt_caching: \"true\"\n",
    false
)]
#[case::a_yaml_false("litellm_settings:\n  enable_anthropic_prompt_caching: false\n", false)]
fn the_config_file_flag_turns_prompt_caching_on(#[case] yaml: &str, #[case] marked: bool) {
    let marks = marks_of(&gateway_cache(&load(yaml)).0);
    assert_eq!(marks.contains("cache_control"), marked);
}

#[rstest]
#[case::a_stored_true_over_an_unset_config("", false, "true", true)]
#[case::a_stored_false_over_a_config_true(ENABLED, true, "false", false)]
#[case::a_stored_string_true_turns_it_off(ENABLED, true, r#""true""#, false)]
fn db_override_enable_anthropic_prompt_caching(
    #[case] yaml: &str,
    #[case] before: bool,
    #[case] stored: &str,
    #[case] after: bool,
) {
    let (cache, overrides) = gateway_cache(&load(yaml));
    assert_eq!(marks_of(&cache).contains("cache_control"), before);
    overrides.set(
        "enable_anthropic_prompt_caching",
        serde_json::from_str(stored).unwrap(),
    );
    assert_eq!(marks_of(&cache).contains("cache_control"), after);
}

#[rstest]
#[case::a_stored_one_hour("", r#""1h""#, Some("1h"))]
#[case::a_stored_five_minutes(ONE_HOUR, r#""5m""#, Some("5m"))]
#[case::a_stored_unknown_ttl(ONE_HOUR, r#""2h""#, None)]
#[case::a_stored_null_ttl(ONE_HOUR, "null", None)]
fn db_override_anthropic_prompt_caching_ttl(
    #[case] ttl_line: &str,
    #[case] stored: &str,
    #[case] ttl: Option<&str>,
) {
    let (cache, overrides) = gateway_cache(&load(&format!("{ENABLED}{ttl_line}")));
    overrides.set(
        "anthropic_prompt_caching_ttl",
        serde_json::from_str(stored).unwrap(),
    );
    let marks = marks_of(&cache);
    assert!(marks.contains("cache_control"));
    assert_eq!(marks.contains("\"ttl\":\"1h\""), ttl == Some("1h"));
    assert_eq!(marks.contains("\"ttl\":\"5m\""), ttl == Some("5m"));
}

// each call loads the store, so a reload without the model's prompt caching flag stops the marks
#[test]
fn gateway_cache_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::bundled());
    let cache = GatewayCache::new(
        &load(ENABLED),
        &BTreeMap::new(),
        Arc::default(),
        Arc::clone(&store),
    );
    assert!(marks_of(&cache).contains("cache_control"));
    store.store(Arc::default());
    assert!(!marks_of(&cache).contains("cache_control"));
}

fn gateway_cache(config: &Config) -> (GatewayCache, Arc<RuntimeOverrides>) {
    let overrides = Arc::new(RuntimeOverrides::default());
    let built = GatewayCache::new(
        config,
        &BTreeMap::new(),
        Arc::clone(&overrides),
        Arc::new(CatalogStore::bundled()),
    );
    (built, overrides)
}

fn marks_of(cache: &GatewayCache) -> String {
    let messages: Vec<Json> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let mut kwargs = IndexMap::new();
    let outcome = cache
        .maybe_inject_cache_control(CacheControlRequest {
            messages: &messages,
            system: None,
            kwargs: &mut kwargs,
            model: "anthropic/claude-sonnet-4-5",
            custom_llm_provider: None,
            tools: None,
            api_base: None,
        })
        .unwrap();
    serde_json::to_string(&outcome.messages).unwrap()
}
