#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook as _, CacheControlRequest,
};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::super::cache::GatewayCache;
use super::load;

#[test]
fn the_prompt_caching_flag_comes_from_the_environment_the_gateway_reads() {
    let enabled = BTreeMap::from([(
        "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING".to_owned(),
        "true".to_owned(),
    )]);
    assert!(cache_control_marks(&enabled).contains("cache_control"));
    assert!(!cache_control_marks(&BTreeMap::new()).contains("cache_control"));
}

fn cache_control_marks(environment: &BTreeMap<String, String>) -> String {
    let config = load("");
    let messages: Vec<Json> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let cache = GatewayCache::new(&config, environment);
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
