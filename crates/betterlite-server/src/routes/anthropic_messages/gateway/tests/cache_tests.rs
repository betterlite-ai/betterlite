#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook as _, CacheControlRequest,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::json;

use super::super::GatewayRouterMessages;
use super::super::cache::GatewayCache;
use super::{GatewayMessagesDispatch, MESSAGE, answering, clock, load, no_interceptors, object};
use crate::app::inference::router_completion::proxy_seam;
use crate::routes::anthropic_messages::dispatch_and_routing;
use crate::routes::tests::{state_for, state_in};

const ENABLED: &str = "enable_anthropic_prompt_caching";
const TTL: &str = "anthropic_prompt_caching_ttl";

#[test]
fn the_prompt_caching_flag_comes_from_the_environment_the_gateway_reads() {
    let enabled = BTreeMap::from([(
        "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING".to_owned(),
        "true".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: enabled.clone(),
    }
    .load("")
    .unwrap();
    let store = Arc::new(CatalogStore::bundled());
    let on = GatewayCache::new(
        &config,
        &enabled,
        Arc::default(),
        Arc::clone(&store),
        Arc::default(),
    );
    let off = GatewayCache::new(
        &load(""),
        &BTreeMap::new(),
        Arc::default(),
        store,
        Arc::default(),
    );
    assert!(cache_control_marks(&on).contains("cache_control"));
    assert!(!cache_control_marks(&off).contains("cache_control"));
}

#[tokio::test]
async fn db_override_enable_anthropic_prompt_caching() {
    let config = load(
        "litellm_settings: {enable_anthropic_prompt_caching: true, anthropic_prompt_caching_ttl: 1h}",
    );
    let state = state_for(&config);
    let overrides = &state.shared.config_sync.runtime_overrides;
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let cache = &dispatch.parts.cache;
    assert!(cache_control_marks(cache).contains(r#""ttl":"1h""#));
    overrides.set(ENABLED, json!(false));
    assert!(!cache_control_marks(cache).contains("cache_control"));
    overrides.set(ENABLED, json!("true"));
    assert!(!cache_control_marks(cache).contains("cache_control"));
    overrides.set(ENABLED, json!(null));
    assert!(cache_control_marks(cache).contains("cache_control"));
    overrides.set(ENABLED, json!(true));
    assert!(cache_control_marks(cache).contains(r#""ttl":"1h""#));
}

#[tokio::test]
async fn db_override_anthropic_prompt_caching_ttl() {
    let environment = BTreeMap::from([(
        "LITELLM_ANTHROPIC_PROMPT_CACHING_TTL".to_owned(),
        "1h".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("")
    .unwrap();
    let state = state_in(&config, environment);
    let overrides = &state.shared.config_sync.runtime_overrides;
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let cache = &dispatch.parts.cache;
    assert!(!cache_control_marks(cache).contains("cache_control"));
    overrides.set(ENABLED, json!(true));
    assert!(cache_control_marks(cache).contains(r#""ttl":"1h""#));
    overrides.set(TTL, json!(null));
    let reset = cache_control_marks(cache);
    assert!(reset.contains(r#""type":"ephemeral""#));
    assert!(!reset.contains("ttl"));
    overrides.set(TTL, json!("5m"));
    assert!(cache_control_marks(cache).contains(r#""ttl":"5m""#));
    overrides.set(TTL, json!("1H"));
    let bare = cache_control_marks(cache);
    assert!(bare.contains(r#""type":"ephemeral""#));
    assert!(!bare.contains("ttl"));
    overrides.set(TTL, json!("1h"));
    assert!(cache_control_marks(cache).contains(r#""ttl":"1h""#));
}

#[tokio::test]
async fn db_override_anthropic_prompt_caching_ttl_router() {
    let state = state_for(&load(
        "litellm_settings: {enable_anthropic_prompt_caching: true}",
    ));
    let seam = proxy_seam(&state).unwrap();
    let router = GatewayRouterMessages::new(&state, &seam).unwrap();
    let cache = &router.parts.cache;
    assert!(!cache_control_marks(cache).contains("ttl"));
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set(TTL, json!("1h"));
    assert!(cache_control_marks(cache).contains(r#""ttl":"1h""#));
    overrides.set(ENABLED, json!(false));
    assert!(!cache_control_marks(cache).contains("cache_control"));
}

#[tokio::test]
async fn db_override_enable_anthropic_prompt_caching_messages_dispatch() {
    let state = state_for(&load(""));
    let (dispatch, _routing) = dispatch_and_routing(&state);
    let upstream = answering(MESSAGE);
    let data = object(&format!(
        r#"{{"model":"anthropic/claude-sonnet-4-5","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"http://{}","api_key":"sk-upstream"}}"#,
        upstream.address
    ));
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set(ENABLED, json!(true));
    overrides.set(TTL, json!("1h"));
    dispatch.dispatch(data, None).await.unwrap();
    let request = upstream.finish().unwrap();
    assert!(request.body.contains(r#""cache_control""#));
    assert!(request.body.contains(r#""ttl":"1h""#));
}

#[rstest]
#[case::supported("openai", true, "prompt_cache_breakpoint")]
#[case::disabled("openai", false, "cache_control")]
#[case::other_provider("anthropic", true, "cache_control")]
fn the_map_selects_the_breakpoint_dialect_for_a_bare_model(
    #[case] provider: &str,
    #[case] flag: bool,
    #[case] expected: &str,
) {
    let source = format!(
        r#"{{"custom":{{"litellm_provider":"{provider}","supports_prompt_cache_breakpoint":{flag}}}}}"#
    );
    let store = CatalogStore::from(Arc::new(CatalogSnapshot {
        cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
        catalog: Arc::default(),
        provenance: CatalogProvenance::default(),
    }));
    let cache = GatewayCache::new(
        &load(""),
        &BTreeMap::new(),
        Arc::default(),
        Arc::new(store),
        Arc::default(),
    );
    let messages: Vec<Json> = serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    let mut kwargs = serde_json::from_str(
        r#"{"cache_control_injection_points":[{"location":"message","role":"user","index":null,"control":null}]}"#,
    ).unwrap();
    let outcome = cache
        .maybe_inject_cache_control(CacheControlRequest {
            messages: &messages,
            system: None,
            kwargs: &mut kwargs,
            model: "custom",
            custom_llm_provider: None,
            tools: None,
            api_base: None,
        })
        .unwrap();
    let marked = serde_json::to_string(&outcome.messages).unwrap();
    assert!(marked.contains(expected));
}

pub(super) fn cache_control_marks(cache: &GatewayCache) -> String {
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
