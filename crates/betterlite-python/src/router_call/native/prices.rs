use crate::completion::RagCompletion;
use crate::router_call::convert::{NativeErrorPayload, OBJECT, REQUEST, object_text};
use crate::router_call::endpoints::request::check_size;
use crate::router_call::error::native;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::router_completion::{
    RouterCompletion,
    types::{RouterError, Selection},
};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use std::sync::Arc;

#[pyclass(module = "betterlite._native", frozen)]
#[derive(Clone)]
pub(super) struct Registration {
    pub(super) router: RouterCompletion,
    pub(super) target: Arc<RagCompletion>,
}

impl Registration {
    // Selection and preparation still precede a Python mock exception, even without a provider attempt.
    async fn register(&self, mut request: JsonObject, sync: bool) -> Result<(), RouterError> {
        let group = text(&request, "model").ok_or("model param not passed in.")?;
        let messages = request
            .get("messages")
            .ok_or("messages param not passed in.")?;
        let specific = text(&request, "specific_deployment");
        let selection = Selection(group, messages, specific, &request, None, None);
        let parts = &self.router.parts;
        let deployment = if sync {
            parts.routing.select_sync(&selection).await
        } else {
            parts.routing.select(&selection).await
        }?;
        let mut params = parts.reasoning.params(&deployment, &request);
        parts.clients.update(&deployment, &mut request)?;
        request.shift_remove("model");
        self.router
            .update_kwargs_with_default_litellm_params(&mut request, "metadata")?;
        params.extend(request);
        self.target.register_prices(params).await?;
        Ok(())
    }
    async fn prepare(&self, request: JsonObject, sync: bool) -> PyResult<()> {
        Box::pin(self.register(request, sync))
            .await
            .map_err(|error| native(NativeErrorPayload::from_router_error(&error)))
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
