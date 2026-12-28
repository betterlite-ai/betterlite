mod arguments;
mod edits;
mod request;
mod selection;
mod settings_target;
mod tests;

use std::fmt::Display;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::deployment_info::get_model_info;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::lar1_routing::strategy::sync_deployment;
use betterlite_router::model_group_info::aggregate::get_model_group_info;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router_ports::proxy_router::model_info::InstalledRouter;
use betterlite_router_ports::router_source::RouterSource;
use futures_util::FutureExt as _;
use pyo3::exceptions::PyNotImplementedError;
use pyo3::types::{PyModule, PyModuleMethods as _};
use pyo3::{Bound, PyAny, PyErr, PyResult, Python, pyclass, pymethods};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use serde::Serialize;
use serde::de::DeserializeOwned;

use self::edits::Edit;
use self::selection::Picker;
use self::settings_target::Target;
use super::convert::{ConvertError, NativeErrorPayload, VALUE_ERROR};
use super::endpoints::request::check_size;
use super::error::native;
use super::native::NativeRouter;

pub(super) fn register(module: &Bound<'_, PyModule>) -> Result<(), PyErr> {
    module.add_class::<NativeRouterCatalog>()?;
    Ok(())
}

fn invalid<E: Display>(error: E) -> PyErr {
    native(NativeErrorPayload::plain(
        VALUE_ERROR,
        format!("invalid router catalog input: {error}"),
    ))
}

fn decode<T: DeserializeOwned>(text: &str) -> Result<T, ConvertError> {
    check_size(text)?;
    serde_json::from_str(text).map_err(|source| ConvertError::Json { source })
}

fn encode<T: Serialize>(answer: &T) -> Result<String, PyErr> {
    serde_json::to_string(answer)
        .map_err(|source| ConvertError::Encode { source })
        .map_err(PyErr::from)
}

#[pyclass(module = "betterlite._native")]
struct NativeRouterCatalog {
    target: Target,
    settings: RouterRuntimeSettings,
    services: Arc<dyn RouteServices>,
    source: Arc<dyn RouterSource>,
}

#[cfg_attr(test, mutants::skip)]
#[pymethods]
impl NativeRouterCatalog {
    #[new]
    #[pyo3(signature = (router, allowed_fails="3"))]
    fn new(router: &NativeRouter, allowed_fails: &str) -> PyResult<Self> {
        let services = &router.endpoints;
        let shared = services.source.current().map_err(invalid)?;
        let default_fails = decode(allowed_fails)?;
        let allowed = shared.settings.allowed_fails.unwrap_or(default_fails);
        let settings = settings_target::initial(router, allowed)?;
        Ok(Self {
            target: Target::new(shared)?,
            settings,
            services: Arc::clone(&services.fallbacks.services),
            source: Arc::clone(&services.source),
        })
    }

    fn model_list(&self, model_name: &str, team_id: &str) -> PyResult<String> {
        let name: Option<String> = decode(model_name)?;
        let team: Option<String> = decode(team_id)?;
        let snapshot = self.target.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        let rows = lookup
            .get_model_list(name.as_deref(), team.as_deref())
            .map_err(invalid)?;
        encode(&rows.iter().map(DeploymentSpec::to_json).collect::<Vec<_>>())
    }

    fn model_names(&self, team_id: &str) -> PyResult<String> {
        let team: Option<String> = decode(team_id)?;
        let snapshot = self.target.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        let names = lookup.get_model_names(team.as_deref()).map_err(invalid)?;
        encode(&names)
    }

    fn model_ids(&self, model_name: &str, exclude_team_models: &str) -> PyResult<String> {
        let name: Option<String> = decode(model_name)?;
        let snapshot = self.target.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        encode(&lookup.get_model_ids(name.as_deref(), decode(exclude_team_models)?))
    }

    fn has_model_id(&self, id: &str) -> PyResult<String> {
        let candidate: String = decode(id)?;
        let snapshot = self.target.router.catalog_snapshot();
        encode(&snapshot.id_index.contains_key(&candidate))
    }

    fn deployment(&self, model_id: &str) -> PyResult<String> {
        let key: String = decode(model_id)?;
        let snapshot = self.target.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        let row = lookup.get_deployment(&key).map_err(invalid)?;
        encode(&row.map(DeploymentSpec::to_json))
    }

    fn model_info(&self, id: &str) -> PyResult<String> {
        let key: String = decode(id)?;
        let snapshot = self.target.router.catalog_snapshot();
        let row = get_model_info(&CatalogSnapshot { catalog: &snapshot }, &key).map_err(invalid)?;
        encode(&row.map(DeploymentSpec::to_json))
    }

    fn model_group_info(&self, model_group: &str) -> PyResult<String> {
        let name: String = decode(model_group)?;
        let router = &self.target.router;
        let installed = InstalledRouter::new(router);
        let catalog = CatalogSnapshot {
            catalog: &installed.snapshot,
        };
        let resolution = &installed.resolution;
        let cost_map = router.cost_map_snapshot();
        let sources = GroupSources {
            deployment_info: &installed.metadata(&catalog),
            providers: &ContextProviderResolver { resolution },
            parameters: &ChatParams {
                resolution,
                cost_map: &cost_map,
            },
            cost_map: &cost_map,
            fast_mode_catalog: &router.fast_mode,
        };
        let lookup = self.target.lookup(&installed.snapshot);
        let mut keys = ModelCostKeys::default();
        let group = get_model_group_info(&lookup, &sources, &name, &mut keys)
            .now_or_never()
            .ok_or_else(|| invalid("model group metadata is unavailable"))?
            .map_err(invalid)?;
        encode(&group.map(|info| info.to_json()))
    }

    fn model_access_groups(
        &self,
        model_name: &str,
        model_access_group: &str,
        team_id: &str,
    ) -> PyResult<String> {
        let name: Option<String> = decode(model_name)?;
        let group: Option<String> = decode(model_access_group)?;
        let team: Option<String> = decode(team_id)?;
        let router = &self.target.router;
        let snapshot = router.catalog_snapshot();
        let answer = router
            .access_groups
            .get_model_access_groups(
                &self.target.lookup(&snapshot),
                name.as_deref(),
                group.as_deref(),
                team.as_deref(),
            )
            .map_err(invalid)?;
        encode(&answer)
    }

    fn attributes(&self) -> PyResult<String> {
        // The public listings expand aliases and hide team names, unlike Router.model_list and model_names.
        let catalog = self.target.router.catalog_snapshot();
        let rows: Vec<_> = catalog.models.iter().map(DeploymentSpec::to_json).collect();
        encode(&(rows, &catalog.model_names, &self.settings.values))
    }

    fn set_model_list(&mut self, list: &str) -> PyResult<String> {
        let rows = decode(list)?;
        let result = self.target.edit(Edit::Set(rows))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }

    fn add_deployment(&mut self, deployment: &str) -> PyResult<String> {
        let spec = edits::deployment(deployment)?;
        let result = self.target.edit(Edit::Add(spec))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }

    fn upsert_deployment(&mut self, deployment: &str) -> PyResult<String> {
        let spec = edits::deployment(deployment)?;
        let result = self.target.edit(Edit::Upsert(spec))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }

    fn delete_deployment(&mut self, id: &str) -> PyResult<String> {
        let key = decode(id)?;
        let result = self.target.edit(Edit::Delete(key))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }

    fn get_settings(&self) -> PyResult<String> {
        let view = self.target.view()?;
        let settings = self.settings.get_settings(&view);
        encode(&settings)
    }

    fn update_settings(&mut self, pairs: &str) -> PyResult<String> {
        let changes: Vec<(String, JsonValue)> = decode(pairs)?;
        self.target.prepare(&changes);
        self.settings
            .update_settings(&mut self.target, &changes)
            .map_err(invalid)?;
        encode(&())
    }

    fn available_deployment(&self, py: Python<'_>, request: &str) -> PyResult<String> {
        let input = decode(request)?;
        let picker = Picker::new(self, input)?;
        if picker.lar1.is_some() {
            let Err(error) = sync_deployment();
            return Err(PyNotImplementedError::new_err(error.to_string()));
        }
        py.detach(move || get_runtime().block_on(picker.select()))
    }

    fn aavailable_deployment<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let input = decode(request)?;
        let picker = Picker::new(self, input)?;
        future_into_py(py, picker.select())
    }
}
