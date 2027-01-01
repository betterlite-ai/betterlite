#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_context::anthropic_catalog_lookup::model_capability;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook as _, CacheControlRequest,
};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::json;

use super::super::GatewayRouterMessages;
use super::super::host::GatewayHost;
use super::{
    GatewayMessagesDispatch, MESSAGE, answer_of, answering, anthropic_config, clock, error_of,
    load, no_interceptors, object, raw_snapshot, text_of,
};
use crate::app::inference::router_completion::proxy_seam;
use crate::messages_call::outcome::MessagesDispatch as _;
use crate::routes::anthropic_messages::dispatch_and_routing;
use crate::routes::tests::{state_for, state_in};

const ENABLED: &str = "enable_anthropic_prompt_caching";
const TTL: &str = "anthropic_prompt_caching_ttl";

#[tokio::test]
async fn the_prompt_caching_flag_comes_from_the_environment_the_gateway_reads() {
    let enabled = BTreeMap::from([(
        "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING".to_owned(),
        "true".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: enabled.clone(),
    }
    .load("")
    .unwrap();
    let on = GatewayMessagesDispatch::new(&state_in(&config, enabled), no_interceptors(), clock());
    let off = GatewayMessagesDispatch::new(&state_for(&load("")), no_interceptors(), clock());
    assert!(
        cache_control_marks(&on.parts.host.as_ref().unwrap().current()).contains("cache_control")
    );
    assert!(
        !cache_control_marks(&off.parts.host.as_ref().unwrap().current()).contains("cache_control")
    );
}

#[tokio::test]
async fn db_override_enable_anthropic_prompt_caching() {
    let config = load(
        "litellm_settings: {enable_anthropic_prompt_caching: true, anthropic_prompt_caching_ttl: 1h}",
    );
    let state = state_for(&config);
    let overrides = &state.shared.config_sync.runtime_overrides;
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let cache = &dispatch.parts.host.as_ref().unwrap().current();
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
    let cache = &dispatch.parts.host.as_ref().unwrap().current();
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
    let cache = &router.parts.host.as_ref().unwrap().current();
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
#[tokio::test]
async fn the_map_selects_the_breakpoint_dialect_for_a_bare_model(
    #[case] provider: &str,
    #[case] flag: bool,
    #[case] expected: &str,
) {
    let source = format!(
        r#"{{"custom":{{"litellm_provider":"{provider}","supports_prompt_cache_breakpoint":{flag}}}}}"#
    );
    let state = state_for(&load(""));
    state.shared.model_cost.store(Arc::new(CatalogSnapshot {
        cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
        catalog: Arc::default(),
        provenance: CatalogProvenance::default(),
    }));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let cache = &dispatch.parts.host.as_ref().unwrap().current();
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

#[tokio::test]
async fn qualified_cache_policy_follows_a_swapped_cost_map() {
    let state = state_for(&load(
        "litellm_settings: {enable_anthropic_prompt_caching: true}",
    ));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let hosts = dispatch.parts.host.as_ref().unwrap();
    let messages: Vec<Json> = serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    let marked = || {
        let mut kwargs = IndexMap::new();
        let outcome = hosts
            .current()
            .maybe_inject_cache_control(CacheControlRequest {
                messages: &messages,
                system: None,
                kwargs: &mut kwargs,
                model: "claude-example",
                custom_llm_provider: Some("vertex_ai"),
                tools: None,
                api_base: None,
            })
            .unwrap();
        serde_json::to_string(&outcome.messages)
            .unwrap()
            .contains("cache_control")
    };
    let store = &state.shared.model_cost;
    store.store(raw_snapshot(
        br#"{"claude-example":{"supports_prompt_caching":true},"vertex_ai/Claude-example":{}}"#,
    ));
    assert!(marked());
    store.store(raw_snapshot(
        br#"{"claude-example":{"supports_prompt_caching":true},"vertex_ai/Claude-example":{"supports_prompt_caching":false}}"#,
    ));
    assert!(!marked());
}

// LiteLLM expands a reloaded alias into a key of its own, so automatic caching marks it like its canonical entry
#[tokio::test]
async fn automatic_caching_marks_an_alias_a_reload_declares() {
    let state = state_for(&load(
        "litellm_settings: {enable_anthropic_prompt_caching: true}",
    ));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let hosts = dispatch.parts.host.as_ref().unwrap();
    let reload = |aliases: &str| {
        let source = format!(
            r#"{{"anthropic/claude-canonical":{{"litellm_provider":"anthropic","mode":"chat","supports_prompt_caching":true{aliases}}}}}"#
        );
        state.shared.model_cost.store(Arc::new(CatalogSnapshot {
            catalog: Arc::new(
                ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap(),
            ),
            cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
            provenance: CatalogProvenance::default(),
        }));
        marks_for(&hosts.current(), "anthropic/claude-live").contains("cache_control")
    };
    assert!(!reload(""));
    assert!(reload(r#","aliases":["anthropic/claude-live"]"#));
}

pub(super) fn cache_control_marks(host: &GatewayHost) -> String {
    marks_for(host, "anthropic/claude-sonnet-4-5")
}

fn marks_for(host: &GatewayHost, model: &str) -> String {
    let messages: Vec<Json> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let mut kwargs = IndexMap::new();
    let outcome = host
        .maybe_inject_cache_control(CacheControlRequest {
            messages: &messages,
            system: None,
            kwargs: &mut kwargs,
            model,
            custom_llm_provider: None,
            tools: None,
            api_base: None,
        })
        .unwrap();
    serde_json::to_string(&outcome.messages).unwrap()
}

#[tokio::test]
async fn messages_reuses_the_runtime_catalog_and_pins_cache_facts_during_a_call() {
    let state = state_for(&load(
        "litellm_settings: {enable_anthropic_prompt_caching: true}",
    ));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let hosts = dispatch.parts.host.as_ref().unwrap();
    let runtime = state.anthropic_runtime.runtime.as_ref().unwrap();
    let before = hosts.current();
    let snapshot = runtime.catalog_store.load();
    let raw = runtime.catalogs.current(&snapshot);
    assert!(Arc::ptr_eq(&before.anthropic.source, &raw));
    let expanded = runtime.catalogs.model_cost(&snapshot);
    assert!(Arc::ptr_eq(&before.anthropic.map, &expanded.map));
    assert!(Arc::ptr_eq(&before.anthropic.catalog, &snapshot.catalog));
    state.shared.model_cost.store(Arc::default());
    let after = hosts.current();
    assert!(!Arc::ptr_eq(&before.anthropic.map, &after.anthropic.map));
    assert!(Arc::ptr_eq(
        &before.anthropic.patterns,
        &after.anthropic.patterns
    ));
    assert!(!Arc::ptr_eq(
        &before.anthropic.source,
        &after.anthropic.source
    ));
    assert!(Arc::ptr_eq(
        &before.anthropic.packaged,
        &after.anthropic.packaged
    ));
    assert_eq!(
        model_capability(
            &after.anthropic.patterns,
            &after.anthropic.source,
            &after.anthropic.packaged,
            "claude-opus-4-7",
            "supports_sampling_params",
        ),
        Some(false)
    );
    assert!(cache_control_marks(&before).contains("cache_control"));
    assert!(!cache_control_marks(&after).contains("cache_control"));
}

#[tokio::test]
async fn packaged_sampling_follows_a_swapped_cost_map() {
    let upstream = answering(MESSAGE);
    let base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&base));
    let store = &state.shared.model_cost;
    store.store(raw_snapshot(
        br#"{"claude-sonnet-5-5":{"supports_sampling_params":true}}"#,
    ));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"anthropic/claude-sonnet-5-5","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{base}","api_key":"sk-upstream","temperature":0}}"#
    ));
    let first = dispatch.dispatch(data.clone(), None).await.unwrap();
    assert_eq!(text_of(&answer_of(first)), Some("hello"));
    assert!(upstream.finish().unwrap().body.contains("temperature"));
    store.store(raw_snapshot(br#"{"claude-sonnet-5-5":{"mode":"chat"}}"#));
    let error = error_of(dispatch.dispatch(data, None).await);
    assert_eq!(error.status(), 400);
    assert!(error.to_string().contains("temperature"));
}
