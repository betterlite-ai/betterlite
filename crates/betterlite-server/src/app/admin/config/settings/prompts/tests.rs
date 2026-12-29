#![cfg(test)]

use super::{Catalog, Host, Prices, Resources, Rows, live::deployment, routes};
use crate::app::spend::cli_writer_store;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback, ProxyCallbackSource,
};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
use crate::proxy_logging::testing::proxy_logging_with_limiter;
use crate::proxy_router::tests::{model_id_of, router_from_config};
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::auth_key_lookup::tests::{config, database};
use crate::state::sdk_callbacks::tests::entry;
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use betterlite_anthropic::cache_aware_routing::services::{
    CacheCostService as _, PriceRequest, ScenarioRequest,
};
use betterlite_auth::auth_errors::request_state::ReceivedClock;
use betterlite_auth::auth_model_patterns::view::DeploymentView;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::cost::prompt_cache_scenarios::prompt_cache_prediction::{
    RequestHook, has_request_transforms,
};
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::postgres_store::rows::Query;
use betterlite_models::{decisions::Json, savings_pricing::context::SavingsPricingContext as _};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_ops::prompt_cache_routes::PREDICT_PATH;
use betterlite_server_ops::{
    prompt_cache_routes::{predict::host::PredictionHost as _, requests::RawRows as _},
    redis_cache_wiring::build::RedisCacheRequest,
};
use chrono::DateTime;
use chrono::Utc;
use futures_util::future::{BoxFuture, ready};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use tower::ServiceExt as _;

fn prediction_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o}\n")
    .unwrap()
}

#[tokio::test]
async fn oneshot_prediction_uses_the_deployment_and_access_view() {
    let loaded = prediction_config();
    let state = state_for(&loaded);
    let router = router_from_config(&loaded, false);
    let catalog = Catalog(router.catalog_snapshot());
    let prices = Prices(Arc::clone(state.cost_service.service.as_ref().unwrap()));
    let mut resources = Resources::new(&state, prices);
    resources.logging = proxy_logging_with_limiter().unwrap().logging;
    let hook = &resources
        .logging
        .limiter
        .get()
        .unwrap()
        .callbacks
        .proxy_hook;
    *resources.logging.core.listed.write().unwrap() = Arc::from([Arc::clone(hook)]);
    let host = Host {
        snapshot: state.shared.model_cost.load(),
        resources: Arc::new(resources),
        access: DeploymentView::default(),
        catalog: Some(catalog),
    };
    assert!(!has_request_transforms(&host.transforms()));
    state
        .sdk_callbacks
        .replace("custom", Some(entry("custom")))
        .unwrap();
    let transforms = host.transforms();
    assert!(has_request_transforms(&transforms));
    assert!(
        transforms
            .iter()
            .any(|logger| logger.overridden_hooks.contains(&RequestHook::Request))
    );
    assert!(transforms.iter().any(|logger| {
        logger
            .overridden_hooks
            .contains(&RequestHook::DeploymentCall)
    }));
    check_host_dependencies(&host, &state);
    check_deployment_view(&host);
}

fn check_host_dependencies(host: &Host, state: &ServerState) {
    assert!(host.limiter().is_some());
    assert!(host.access_context().view.is_some());
    let deps = host.access_dependencies();
    assert!(deps.now > 0.0_f64);
    assert_eq!(deps.teams.is_some(), host.resources.ports.is_some());
    assert_eq!(deps.projects.is_some(), host.resources.ports.is_some());
    assert_eq!(
        host.counter().request_timeout,
        state.shared.client.limits.read_timeout
    );
}

fn check_deployment_view(host: &Host) {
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
    assert_eq!(record.model.as_deref(), Some("openai/gpt-4o"));
    assert_eq!(host.deployment(&record).unwrap().deployment_id, id);
    let catalog = &host.catalog.as_ref().unwrap().0;
    let index = catalog.id_index[id];
    let mut spec = catalog.models[index].clone();
    spec.model_info.insert(
        "access_groups".to_owned(),
        Json::List(vec![Json::Text("internal".to_owned())]),
    );
    let projected = deployment(&spec).unwrap();
    assert_eq!(projected.model_name, "chat");
    assert_eq!(projected.access_groups, ["internal"]);
}

#[tokio::test]
async fn oneshot_prediction_shares_usage_cache_and_catalog_prices() {
    let mut loaded = prediction_config();
    loaded.sections.gemini_cache_create.minimum_token_override = Some(8192);
    let mut state = state_for(&loaded);
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.clock = Arc::new(BillingTime);
    let prices = Prices(Arc::clone(state.cost_service.service.as_ref().unwrap()));
    let host = Host {
        snapshot: state.shared.model_cost.load(),
        resources: Arc::new(Resources::new(&state, prices)),
        access: DeploymentView::default(),
        catalog: None,
    };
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
    let usage = host.resources.logging.internal_usage_cache();
    *usage.redis_cache.write().unwrap() = Some(Arc::new(redis));
    assert!(cache.has_redis());
    let model = "claude-sonnet-4-20250514";
    assert_eq!(services.minimum.minimum_tokens(model), 8192);
    assert_eq!(services.billing_time, DateTime::UNIX_EPOCH);
    check_catalog_prices(&host.resources.prices, model).await;
}

async fn check_catalog_prices(prices: &Prices, model: &str) {
    assert!(prices.public_lookup().raw_cost_map_entry(model).is_some());
    assert_eq!(
        prices
            .resolve_model(model, Some("anthropic"))
            .unwrap()
            .provider,
        "anthropic"
    );
    assert!(prices.deployment_price(None, model).await.is_none());
    check_prices(prices, model).await;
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

struct BillingTime;

impl ReceivedClock for BillingTime {
    fn now(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }
}

async fn prediction(app: &Router, id: &str) -> (StatusCode, String) {
    let payload = format!(
        r#"{{"current_deployment_id":"{id}","candidate_deployment_id":"{id}","request":{{}}}}"#
    );
    let request = Request::post(PREDICT_PATH)
        .extension(master_caller())
        .body(Body::from(payload))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn oneshot_prediction_tracks_catalog_replacements_after_mount() {
    let loaded = prediction_config();
    let state = state_for(&loaded);
    let app = routes(&state);
    let router = router_from_config(&loaded, false);
    let id = model_id_of(&router, "openai/gpt-4o");
    assert_eq!(
        prediction(&app, &id).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let populated = router.catalog_snapshot();
    *router.catalog.write().unwrap() = Arc::new(DeploymentCatalog::default());
    assert!(state.shared.router.install(router));
    let live = state.shared.router.get().unwrap();
    assert_eq!(prediction(&app, &id).await.0, StatusCode::NOT_FOUND);
    *live.catalog.write().unwrap() = populated;
    let (status, body) = prediction(&app, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("unsupported_prompt_shape"));
    check_live_transforms(&app, &state, &id).await;
    *live.catalog.write().unwrap() = Arc::new(DeploymentCatalog::default());
    assert_eq!(prediction(&app, &id).await.0, StatusCode::NOT_FOUND);
}

async fn check_live_transforms(app: &Router, state: &ServerState, id: &str) {
    let callback: Arc<dyn ProxyCallback> = Arc::new(PromptRewrite);
    let source = Arc::new(Rewrites(RwLock::new(Some(Arc::clone(&callback)))));
    add_proxy_callbacks(&state.shared.proxy_logging, Arc::<Rewrites>::clone(&source));
    let transformed = prediction(app, id).await;
    assert!(transformed.1.contains("unsupported_request_transform"));
    *source.0.write().unwrap() = None;
    assert!(
        prediction(app, id)
            .await
            .1
            .contains("unsupported_prompt_shape")
    );
    *source.0.write().unwrap() = Some(Arc::clone(&callback));
    state
        .shared
        .proxy_logging
        .proxy_hook_mapping
        .write()
        .unwrap()
        .insert("registered".to_owned(), callback);
    assert!(
        prediction(app, id)
            .await
            .1
            .contains("unsupported_prompt_shape")
    );
}

struct Rewrites(RwLock<Option<Arc<dyn ProxyCallback>>>);

impl ProxyCallbackSource for Rewrites {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let active = self.0.read().unwrap();
        Box::pin(ready(active.iter().cloned().collect()))
    }
}

struct PromptRewrite;

#[async_trait]
impl ProxyCallback for PromptRewrite {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks
    }

    fn class_name(&self) -> &'static str {
        "PromptRewrite"
    }
    fn is_base_logger(&self) -> bool {
        false
    }
    fn enforces_request_content(&self) -> bool {
        false
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        _user: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _kind: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        data.insert("system".to_owned(), JsonValue::from("changed"));
        Ok(PreCallReturn::Data(data.clone()))
    }
}
