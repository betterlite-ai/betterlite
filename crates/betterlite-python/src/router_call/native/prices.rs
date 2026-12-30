use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::{JsonObject, merge::update_dictionary};
use betterlite_models::request_pricing::entry::build_custom_pricing_entry;
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::completion_request::error::PricingFailure;
use betterlite_sdk::completion_request::ports::{PricingRegistration, RetainedPricing};
use betterlite_sdk::router_completion::{RouterCompletion, types::Selection};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use crate::completion::{RagCompletion, error::call_error};
use crate::router_call::convert::{OBJECT, REQUEST, object_text};
use crate::router_call::endpoints::request::check_size;

pub(in crate::router_call) struct RouterPrices {
    pub(in crate::router_call) shared: Arc<RetainedPricing>,
    pub(in crate::router_call) router: Arc<ProxyRouter>,
}

#[async_trait]
impl PricingRegistration for RouterPrices {
    async fn register_custom_pricing(
        &self,
        request: &CustomPricingRequest<'_>,
    ) -> Result<(), PricingFailure> {
        self.shared.register_custom_pricing(request).await
    }
    fn registered_pricing(&self, key: &str) -> JsonObject {
        self.shared.registered_pricing(key)
    }
    fn deployment_pricing(&self, id: &str) -> JsonObject {
        // Only the Router cost map includes deployment tool rates that model_list leaves out.
        let registry = self
            .router
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut rates = if let Some(Json::Object(info)) = registry.model_cost.get(id) {
            let provider = text(info, "litellm_provider").unwrap_or("openai");
            build_custom_pricing_entry(provider, info, None)
        } else {
            JsonObject::new()
        };
        drop(registry);
        update_dictionary(&mut rates, &self.shared.registered_pricing(id));
        rates
    }
}

#[pyclass(module = "betterlite._native", frozen)]
#[derive(Clone)]
pub(super) struct Registration {
    pub(super) router: RouterCompletion,
    pub(super) target: Arc<RagCompletion>,
}

impl Registration {
    // An exception mock has no provider attempt. A failed pick must leave the Python exception intact.
    async fn arguments(&self, mut request: JsonObject, sync: bool) -> Option<JsonObject> {
        let group = text(&request, "model")?;
        let messages = request.get("messages")?;
        let specific = text(&request, "specific_deployment");
        let selection = Selection(group, messages, specific, &request, None, None);
        let parts = &self.router.parts;
        let picked = if sync {
            parts.routing.select_sync(&selection).await
        } else {
            parts.routing.select(&selection).await
        };
        let deployment = picked.ok()?;
        let mut params = parts.reasoning.params(&deployment, &request);
        parts.clients.update(&deployment, &mut request).ok()?;
        request.shift_remove("model");
        self.router
            .update_kwargs_with_default_litellm_params(&mut request, "metadata")
            .ok()?;
        params.extend(request);
        Some(params)
    }
    async fn prepare(&self, request: JsonObject, sync: bool) -> PyResult<()> {
        let Some(params) = self.arguments(request, sync).await else {
            return Ok(());
        };
        self.target
            .register_prices(params)
            .await
            .map_err(|error| call_error(&error))
    }
}
#[pymethods]
impl Registration {
    fn register_prices(&self, py: Python<'_>, request: &str) -> PyResult<()> {
        check_size(request)?;
        let arguments = object_text(request, REQUEST, OBJECT)?;
        py.detach(|| get_runtime().block_on(self.prepare(arguments, true)))
    }
    fn aregister_prices<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        check_size(request)?;
        let arguments = object_text(request, REQUEST, OBJECT)?;
        let registration = self.clone();
        future_into_py(py, async move {
            Box::pin(registration.prepare(arguments, false)).await
        })
    }
}
