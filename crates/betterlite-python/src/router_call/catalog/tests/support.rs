use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use pyo3::types::{PyAnyMethods as _, PyModule};
use pyo3::{Bound, PyAny, PyErr, PyResult, Python};
use pyo3_async_runtimes::tokio::get_runtime;
use std::sync::Arc;
use std::time::Duration;

use super::super::request::Options;
use super::{INITIAL, NativeRouterCatalog, Picker, build, count, decode};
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
        if model_ids.iter().any(|id| id == "b") {
            19.0
        } else {
            5.0
        }
    }
    fn cooldown_list(&self) -> Vec<String> {
        vec!["b".to_owned()]
    }
    fn cooling_deployments<'read>(
        &'read self,
        ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        Box::pin(async move { ids.iter().filter(|id| *id == "b").cloned().collect() })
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
        let error = count(owner, &facts, Strategy::UsageBasedRouting)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("token counter timed out"));
        assert_eq!(owner.waiters.available_permits(), 2);
        drop(held);
    });
}

pub(super) fn latency_rejection(
    id: &str,
    settings: &str,
    probe: &str,
    request: &str,
) -> LimitDetails {
    let rows = r#"[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o","tpm":1},"model_info":{"id":"candidate"}}]"#;
    let expected_id = serde_json::to_string(id).unwrap();
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        catalog
            .set_model_list(&rows.replace("candidate", id))
            .unwrap();
        catalog.update_settings(settings).unwrap();
        let healthy = select_async(&catalog, probe).unwrap();
        assert_eq!(healthy, catalog.deployment(&expected_id).unwrap());
        let error = select_async(&catalog, request).unwrap_err();
        decode(&rate_limit_message(py, &error)).unwrap()
    })
}

pub(super) fn select_async(catalog: &NativeRouterCatalog, input: &str) -> PyResult<String> {
    let picker = Picker::new(catalog, decode(input)?)?;
    get_runtime().block_on(picker.select(false)?)
}

pub(super) type LimitDetails = (String, f64, bool, Vec<String>, Vec<String>);

pub(super) fn rate_limit_message(py: Python<'_>, error: &PyErr) -> String {
    let mut payload = values(&error.value(py).str().unwrap().to_string());
    assert_eq!(
        payload.get("type"),
        Some(&parse(r#""RouterRateLimitError""#))
    );
    let Some(Json::Text(message)) = payload.shift_remove("message") else {
        panic!("missing cooldown details");
    };
    message
}
