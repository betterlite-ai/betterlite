use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use pyo3::types::{PyAnyMethods as _, PyModule};
use pyo3::{Bound, PyAny, Python};
use pyo3_async_runtimes::tokio::get_runtime;
use std::sync::Arc;
use std::time::Duration;

use super::{INITIAL, NativeRouterCatalog, Options, build, count};
use crate::responses::tool_calls::NativeToolCalls;
use crate::router_call::{native::NativeRouter, register};

pub(super) fn router(py: Python<'_>) -> Bound<'_, NativeRouter> {
    configured(py, INITIAL)
}

pub(super) fn configured<'py>(py: Python<'py>, config: &str) -> Bound<'py, NativeRouter> {
    let module = PyModule::new(py, "catalog_test").unwrap();
    register(&module).unwrap();
    assert!(module.hasattr("NativeRouterCatalog").unwrap());
    let tools = Bound::new(py, NativeToolCalls::new().unwrap()).unwrap();
    let class = module.getattr("NativeRouter").unwrap();
    class
        .call1((config, tools))
        .unwrap()
        .cast_into::<NativeRouter>()
        .unwrap()
}

pub(super) fn fixture(py: Python<'_>) -> NativeRouterCatalog {
    let owner = router(py);
    build(&owner.borrow(), "{}").unwrap()
}

pub(super) fn parse(body: &str) -> Json {
    serde_json::from_str(body).unwrap()
}

pub(super) fn values(body: &str) -> JsonObject {
    serde_json::from_str(body).unwrap()
}

pub(super) fn read_settings(handle: &Bound<'_, PyAny>) -> JsonObject {
    let body: String = handle
        .call_method0("get_settings")
        .unwrap()
        .extract()
        .unwrap();
    values(&body)
}

pub(super) struct Cooling;
impl RouteServices for Cooling {
    fn min_cooldown(&self, model_ids: &[String]) -> f64 {
        if model_ids.is_empty() { 5.0 } else { 19.0 }
    }
    fn cooldown_list(&self) -> Vec<String> {
        vec!["a".to_owned()]
    }
    fn cooling_deployments<'read>(
        &'read self,
        ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        Box::pin(async move { ids.to_vec() })
    }
}

pub(super) fn initial_settings(handle: &Bound<'_, PyAny>) -> JsonObject {
    let fallback = handle
        .call_method1("available_deployment", (r#"{"model":"missing"}"#,))
        .unwrap();
    let reply: String = fallback.extract().unwrap();
    assert_eq!(values(&reply).get("model_name"), Some(&parse(r#""red""#)));
    let initial = read_settings(handle);
    assert_eq!(initial.get("fallbacks"), Some(&parse(r#"[{"*":["red"]}]"#)));
    let Some(Json::Object(policy)) = initial.get("retry_policy") else {
        panic!("missing retry policy");
    };
    assert_eq!(policy.get("DefaultRetries"), Some(&parse("2")));
    assert_eq!(
        initial.get("routing_strategy"),
        Some(&parse(r#""simple-shuffle""#))
    );
    assert_eq!(initial.get("routing_strategy_args"), Some(&parse("{}")));
    initial
}
pub(super) fn admission_timeout(catalog: &mut NativeRouterCatalog) {
    let owner = Arc::get_mut(&mut catalog.target.live).unwrap();
    owner.timeout = Duration::ZERO;
    get_runtime().block_on(async {
        let held = owner.admission.acquire_many(4).await.unwrap();
        let facts = Options::default().inputs(None, None);
        assert!(
            count(owner, &facts, Strategy::UsageBasedRouting)
                .await
                .is_none()
        );
        assert_eq!(owner.waiters.available_permits(), 2);
        drop(held);
    });
}
