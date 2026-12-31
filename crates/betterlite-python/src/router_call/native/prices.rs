use super::RouterCompletion;
use crate::completion::RagCompletion;
use crate::router_call::convert::{NativeErrorPayload, OBJECT, REQUEST, object_text};
use crate::router_call::endpoints::request::check_size;
use crate::router_call::error::native;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap as Args;
use betterlite_sdk::router_completion::types::{RouterError, Selection};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use std::sync::Arc;

#[pyclass(module = "betterlite._native", frozen)]
#[derive(Clone)]
pub(super) struct Registration {
    pub(super) router: RouterCompletion,
    pub(super) target: Arc<RagCompletion>,
}

// Selection and preparation still precede a Python mock exception, even without a provider attempt.
async fn register(call: &Registration, mut args: Args, sync: bool) -> Result<(), RouterError> {
    let group = text(&args, "model").ok_or("model param not passed in.")?;
    let messages = args
        .get("messages")
        .ok_or("messages param not passed in.")?;
    let specific = text(&args, "specific_deployment");
    let selection = Selection(group, messages, specific, &args, None, None);
    let router = &call.router;
    let parts = &router.parts;
    let deployment = if sync {
        parts.routing.select_sync(&selection).await
    } else {
        parts.routing.select(&selection).await
    }?;
    let mut params = parts.reasoning.params(&deployment, &args);
    parts.clients.update(&deployment, &mut args)?;
    args.shift_remove("model");
    router.update_kwargs_with_default_litellm_params(&mut args, "metadata")?;
    params.extend(args);
    call.target.register_prices(params).await?;
    Ok(())
}

async fn prepare(call: &Registration, request: Args, sync: bool) -> PyResult<()> {
    register(call, request, sync)
        .await
        .map_err(|error| native(NativeErrorPayload::from_router_error(&error)))
}
#[pymethods]
impl Registration {
    fn register_prices(&self, py: Python<'_>, request: &str) -> PyResult<()> {
        check_size(request)?;
        let arguments = object_text(request, REQUEST, OBJECT)?;
        py.detach(|| get_runtime().block_on(prepare(self, arguments, true)))
    }
    fn aregister_prices<'py>(&self, py: Python<'py>, request: &str) -> PyResult<Bound<'py, PyAny>> {
        check_size(request)?;
        let args = object_text(request, REQUEST, OBJECT)?;
        let call = self.clone();
        future_into_py(py, async move { prepare(&call, args, false).await })
    }
}
