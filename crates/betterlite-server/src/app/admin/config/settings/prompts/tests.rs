#![cfg(test)]

use super::{Catalog, Host, Prices, Rows};
use crate::app::spend::cli_writer_store;
use crate::proxy_logging::testing::proxy_logging_with_limiter;
use crate::proxy_router::tests::{load_config, router_from_config};
use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::tests::{config, database};
use betterlite_anthropic::cache_aware_routing::services::{
    CacheCostService as _, PriceRequest, ScenarioRequest,
};
use betterlite_auth::auth_model_patterns::view::DeploymentView;
use betterlite_db::postgres_store::rows::Query;
use betterlite_models::{decisions::Json, savings_pricing::context::SavingsPricingContext as _};
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_server_ops::{
    prompt_cache_routes::{predict::host::PredictionHost as _, requests::RawRows as _},
    redis_cache_wiring::build::RedisCacheRequest,
};
use chrono::Utc;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::Arc;

#[tokio::test]
async fn oneshot_prediction_uses_the_deployment_and_access_view() {
    let loaded = load_config();
    let state = state_for(&loaded);
    let router = router_from_config(&loaded, false);
    let catalog = Catalog(router.catalog_snapshot());
    let prices = Prices(Arc::clone(state.cost_service.service.as_ref().unwrap()));
    let mut host = Host::new(&state, DeploymentView::default(), Some(catalog), prices);
    host.logging = proxy_logging_with_limiter().unwrap().logging;
    let hook = &host.logging.limiter.get().unwrap().callbacks.proxy_hook;
    *host.logging.core.listed.write().unwrap() = Arc::from([Arc::clone(hook)]);
    assert_eq!(host.transforms().len(), 1);
    assert!(host.limiter().is_some());
    assert!(host.access_context().view.is_some());
    let deps = host.access_dependencies();
    assert!(deps.now > 0.0);
    assert_eq!(deps.teams.is_some(), host.ports.is_some());
    assert_eq!(deps.projects.is_some(), host.ports.is_some());
    assert_eq!(
        host.counter().request_timeout,
        state.shared.client.limits.read_timeout
    );
    let view = host.catalog().unwrap();
    assert_eq!(view.resolve_model_name("absent").unwrap(), None);
    assert_eq!(view.deployment("absent").unwrap(), None);
    assert!(view.model_names().unwrap().contains("chat"));
    let records = view.model_list().unwrap();
    let chat = records.iter().find(|row| row.model_name == "chat").unwrap();
    let id = chat.deployment_id.as_ref().unwrap();
    assert_eq!(
        view.resolve_model_name(id).unwrap().as_deref(),
        Some("chat")
    );
    let record = view.deployment(id).unwrap().unwrap();
    assert_eq!(record.model_name, "chat");
    assert_eq!(host.deployment(&record).unwrap().deployment_id, id);
}

#[tokio::test]
async fn oneshot_prediction_shares_usage_cache_and_catalog_prices() {
    let state = state_for(&load_config());
    let prices = Prices(Arc::clone(state.cost_service.service.as_ref().unwrap()));
    let host = Host::new(&state, DeploymentView::default(), None, prices);
    let resolution = host.resolution();
    let services = host.services(&resolution);
    let cache = services.cache;
    cache.set("key", &Json::Bool(true), 60.0, true).await;
    assert_eq!(cache.get("key").await, Some(Json::Bool(true)));
    assert!(!cache.has_redis());
    let request = RedisCacheRequest {
        overrides: serde_json::from_str(r#"{"host":"127.0.0.1","port":1}"#).unwrap(),
        family: RedisCacheFamily::Standalone,
        namespace: None,
        redis_flush_size: None,
    };
    let wiring = &state.shared.cache_reinit.env.wiring;
    let environment = BTreeMap::<String, String>::new();
    let redis = wiring.build(request, &environment).await.unwrap();
    let usage = host.logging.internal_usage_cache();
    *usage.redis_cache.write().unwrap() = Some(Arc::new(redis));
    assert!(cache.has_redis());
    let model = "claude-sonnet-4-20250514";
    assert!(services.minimum.minimum_tokens(model) > 1);
    assert!(
        host.prices
            .public_lookup()
            .raw_cost_map_entry(model)
            .is_some()
    );
    assert_eq!(
        host.prices
            .resolve_model(model, Some("anthropic"))
            .unwrap()
            .provider,
        "anthropic"
    );
    assert!(host.prices.deployment_price(None, model).await.is_none());
    check_prices(&host.prices, model).await;
}

async fn check_prices(prices: &Prices, model: &str) {
    let deployed = prices.deployment_price(Some(model), model).await.unwrap();
    assert!(!deployed.record.is_empty());
    let tokens = prices.buckets(3000, 100, 1000, 300);
    assert_eq!(tokens.cache_read_input_tokens, 1000);
    let deployment_id = model;
    let scenario = ScenarioRequest {
        model,
        deployment_id,
        tokens: &tokens,
    };
    let price = PriceRequest {
        model,
        deployment_id,
        tokens: &tokens,
        completion_tokens: 10,
    };
    let time = Utc::now();
    let cold = prices.scenario(&scenario, time).unwrap();
    assert!(cold.input_cost > Decimal::ZERO);
    assert!(prices.price(&price, time).unwrap() > cold.input_cost);
}

#[tokio::test]
async fn oneshot_prompt_rows_use_the_writer_store() {
    let fixture = database().await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let reader = Rows(cli_writer_store(&state).unwrap());
    let query = Query {
        sql: "SELECT 'request'::text",
        parameters: Vec::new(),
    };
    assert_eq!(reader.query(&query).await.unwrap(), ["request"]);
    drop(reader);
    drop(state);
    fixture.close_async().await.unwrap();
}
