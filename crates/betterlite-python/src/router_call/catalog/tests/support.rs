use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use futures_util::FutureExt as _;
use pyo3::types::{PyAnyMethods as _, PyModule};
use pyo3::{Bound, PyAny, PyErr, PyResult, Python};
use pyo3_async_runtimes::tokio::get_runtime;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Semaphore, oneshot};
use tokio::{task::yield_now, time::advance};

use super::super::request::{Options, run_count};
use super::{INITIAL, NativeRouterCatalog, Picker, build, count, decode};
use crate::completion::error::NativeError;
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

pub(super) fn assert_catalog_startup(settings: &JsonObject) {
    assert_eq!(settings.get("num_retries"), Some(&parse("4")));
    assert_eq!(settings.get("timeout"), Some(&parse("12.5")));
    assert_eq!(settings.get("cooldown_time"), Some(&parse("9.5")));
    assert_eq!(
        settings.get("context_window_fallbacks"),
        Some(&parse(r#"[{"blue":["red"]}]"#))
    );
    let empty = Json::Object(JsonObject::new());
    assert_eq!(settings.get("model_group_alias"), Some(&empty));
    assert_eq!(settings.get("model_group_retry_policy"), Some(&empty));
    assert_eq!(settings.get("routing_strategy_args"), Some(&empty));
    assert_eq!(
        settings.get("tag_routing_prefix"),
        Some(&Json::Text(String::new()))
    );
    assert_eq!(
        settings.get("enable_tag_filtering"),
        Some(&Json::Bool(false))
    );
    assert_eq!(
        settings.get("enable_weighted_failover"),
        Some(&Json::Bool(false))
    );
    assert_eq!(settings.get("retry_after"), Some(&parse("0")));
    assert_eq!(settings.get("retry_policy"), Some(&Json::Null));
    assert_eq!(settings.get("fallbacks"), Some(&parse("[]")));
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
    let owner = Arc::get_mut(&mut catalog.target.data.live).unwrap();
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

pub(super) fn native_failure(py: Python<'_>, error: &PyErr) -> JsonObject {
    assert!(error.is_instance_of::<NativeError>(py));
    let payload = error.value(py).str().unwrap().to_string();
    values(&payload)
}

pub(super) fn selection_failure(rows: &str, model: &str) -> JsonObject {
    let request = format!(r#"{{"model":"{model}"}}"#);
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        catalog.set_model_list(rows).unwrap();
        let direct = catalog.available_deployment(py, &request);
        let awaited = select_async(&catalog, &request);
        let [sync, asynchronous] =
            [direct, awaited].map(|result| native_failure(py, &result.unwrap_err()));
        assert_eq!(sync.get("type"), asynchronous.get("type"));
        assert_eq!(sync.get("status_code"), asynchronous.get("status_code"));
        assert_eq!(sync.get("model"), asynchronous.get("model"));
        sync
    })
}

pub(super) type LimitDetails = (String, f64, bool, Vec<String>, Vec<String>);

pub(super) fn rate_limit_message(py: Python<'_>, error: &PyErr) -> String {
    let mut payload = native_failure(py, error);
    assert_eq!(
        payload.get("type"),
        Some(&parse(r#""RouterRateLimitError""#))
    );
    let Some(Json::Text(message)) = payload.shift_remove("message") else {
        panic!("missing cooldown details");
    };
    message
}

pub(super) async fn expire_running_job() -> PyErr {
    let slots = Arc::new(Semaphore::new(1));
    let queue = Semaphore::new(1);
    let deadline = Duration::from_secs(10);
    let (started, running) = oneshot::channel();
    let (release, finish) = oneshot::channel();
    let mut job = pin!(run_count(&slots, &queue, deadline, move || {
        started.send(()).unwrap();
        finish.blocking_recv().unwrap();
        Some(17)
    }));
    assert!(job.as_mut().now_or_never().is_none());
    running.await.unwrap();
    advance(Duration::from_secs(11)).await;
    yield_now().await;
    let error = job.as_mut().now_or_never().unwrap().unwrap_err();
    assert_eq!(queue.available_permits(), 1);
    assert_eq!(slots.available_permits(), 0);
    release.send(()).unwrap();
    drop(slots.acquire().await.unwrap());
    assert_eq!(slots.available_permits(), 1);
    error
}
