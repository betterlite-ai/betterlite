mod arguments;
mod edits;
mod request;
mod selection;
mod settings_target;
mod tests;
use self::edits::{Edit, Live};
use self::{selection::Picker, settings_target::Target};
use super::convert::{ConvertError, NativeErrorPayload, VALUE_ERROR};
use super::{endpoints::request::check_size, error::native, native::NativeRouter};
use crate::completion::setup::runtime_config;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::deployment_info::get_model_info;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::model_group_info::aggregate::get_model_group_info;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router_ports::proxy_router::model_info::InstalledRouter;
use betterlite_router_ports::proxy_router::pre_call_inputs::{RouterParams, RouterTokenLimits};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_tokenizer::count::runtime::runtime_counter;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use pyo3::types::{PyAnyMethods as _, PyDict, PyModule, PyModuleMethods as _, PyType};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python, pyclass, pymethods};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;
use tokio::sync::Semaphore;
use uuid::Uuid;
pub(super) fn register(module: &Bound<'_, PyModule>) -> Result<(), PyErr> {
    let class = module.py().get_type::<NativeRouterCatalog>();
    if !class.hasattr("_catalogs")? {
        class.setattr("_catalogs", PyDict::new(module.py()))?;
    }
    module.add_class::<NativeRouterCatalog>()
}
// Each native router owns a unique session. The catalog retains only its services.
impl Drop for NativeRouter {
    fn drop(&mut self) {
        let key = Arc::as_ptr(&self.session).addr();
        Python::try_attach(|py| {
            let class = py.get_type::<NativeRouterCatalog>();
            if let Ok(cache) = class.getattr("_catalogs")
                && let Err(error) = cache.call_method1("pop", (key, py.None()))
            {
                error.write_unraisable(py, Some(&class));
            }
        });
    }
}
fn invalid<E>(error: E) -> PyErr
where
    E: Display,
{
    native(NativeErrorPayload::plain(
        VALUE_ERROR,
        format!("invalid router catalog input: {error}"),
    ))
}
fn decode<T>(text: &str) -> Result<T, ConvertError>
where
    T: DeserializeOwned,
{
    check_size(text)?;
    serde_json::from_str(text).map_err(|source| ConvertError::Json { source })
}
fn encode<T>(answer: &T) -> Result<String, PyErr>
where
    T: Serialize,
{
    serde_json::to_string(answer)
        .map_err(|source| ConvertError::Encode { source })
        .map_err(PyErr::from)
}
#[pyclass(weakref, module = "betterlite._native")]
struct NativeRouterCatalog {
    target: Target,
    settings: RouterRuntimeSettings,
}
impl NativeRouterCatalog {
    fn new(router: &NativeRouter, initial: &str) -> PyResult<Self> {
        let services = &router.endpoints;
        let shared = services.source.current().map_err(invalid)?;
        let mut values: BTreeMap<_, _> = decode(initial)?;
        let retries = &services.fallbacks;
        if values.is_empty() {
            let count = retries.num_retries;
            values.insert("num_retries".to_owned(), JsonValue::from(count));
            let timeout = retries.timeouts.timeout.0;
            values.insert("timeout".to_owned(), JsonValue::from(timeout));
        }
        let source = Arc::clone(&services.source);
        let env = shared.lookup.resolution().environment;
        let session = &router.session;
        let client = Arc::new(session.client.clone());
        let counter = runtime_counter(&runtime_config(), &client, &session.catalog);
        let live = Live {
            config: RouterConstruction::read(&SecretLookup::environment_only(), env),
            router: shared,
            counter: Arc::new(counter.map_err(invalid)?),
            admission: Arc::new(Semaphore::new(4)),
            services: Arc::clone(&retries.services),
            limits: RouterTokenLimits {
                source: Arc::clone(&source),
            },
            params: RouterParams { source },
            timezones: TimeZoneDatabase::from_env(),
            new_id: || Uuid::new_v4().to_string(),
            clock: Arc::clone(&services.parts.completion.parts.clock),
            random: || StdRng::try_from_rng(&mut SysRng).map_err(invalid),
        };
        Ok(Self {
            target: Target::new(live)?,
            settings: RouterRuntimeSettings {
                values,
                routing_groups_input: None,
            },
        })
    }
}
#[cfg_attr(test, mutants::skip)]
#[pymethods]
impl NativeRouterCatalog {
    #[new]
    #[classmethod]
    #[pyo3(signature = (router, initial="{}"))]
    fn shared(cls: &Bound<'_, PyType>, router: &NativeRouter, initial: &str) -> PyResult<Py<Self>> {
        let cache = cls.getattr("_catalogs")?;
        let key = Arc::as_ptr(&router.session).addr();
        if let Some(existing) = cache.call_method1("get", (key,))?.extract()? {
            return Ok(existing);
        }
        let catalog = Py::new(cls.py(), Self::new(router, initial)?)?;
        let entry = cache.call_method1("setdefault", (key, catalog))?;
        entry.extract().map_err(PyErr::from)
    }
    fn model_list(&self, model_name: &str, team_id: &str) -> PyResult<String> {
        let name = decode::<Option<String>>(model_name)?;
        let team = decode::<Option<String>>(team_id)?;
        let snapshot = self.target.live.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        let found = lookup.get_model_list(name.as_deref(), team.as_deref());
        let rows = found.map_err(invalid)?;
        encode(&rows.iter().map(DeploymentSpec::to_json).collect::<Vec<_>>())
    }
    fn model_names(&self, team_id: &str) -> PyResult<String> {
        let team: Option<String> = decode(team_id)?;
        let snapshot = self.target.live.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        let names = lookup.get_model_names(team.as_deref()).map_err(invalid)?;
        encode(&names)
    }
    fn model_ids(&self, model_name: &str, exclude_team_models: &str) -> PyResult<String> {
        let name: Option<String> = decode(model_name)?;
        let snapshot = self.target.live.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        encode(&lookup.get_model_ids(name.as_deref(), decode(exclude_team_models)?))
    }
    fn has_model_id(&self, id: &str) -> PyResult<String> {
        let candidate: String = decode(id)?;
        let snapshot = self.target.live.router.catalog_snapshot();
        encode(&snapshot.id_index.contains_key(&candidate))
    }
    fn deployment(&self, model_id: &str) -> PyResult<String> {
        let key: String = decode(model_id)?;
        let snapshot = self.target.live.router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        let row = lookup.get_deployment(&key).map_err(invalid)?;
        encode(&row.map(DeploymentSpec::to_json))
    }
    fn model_info(&self, id: &str) -> PyResult<String> {
        let key: String = decode(id)?;
        let snapshot = self.target.live.router.catalog_snapshot();
        let row = get_model_info(&CatalogSnapshot { catalog: &snapshot }, &key).map_err(invalid)?;
        encode(&row.map(DeploymentSpec::to_json))
    }
    fn model_group_info(&self, model_group: &str) -> PyResult<String> {
        let name: String = decode(model_group)?;
        let router = &self.target.live.router;
        let installed = InstalledRouter::new(router);
        let snapshot = &installed.snapshot;
        let catalog = CatalogSnapshot { catalog: snapshot };
        let resolution = &installed.resolution;
        let cost_map = &router.cost_map_snapshot();
        let parameters = ChatParams {
            resolution,
            cost_map,
        };
        let sources = GroupSources {
            deployment_info: &installed.metadata(&catalog),
            providers: &ContextProviderResolver { resolution },
            parameters: &parameters,
            cost_map,
            fast_mode_catalog: &router.fast_mode,
        };
        let lookup = self.target.lookup(snapshot);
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
        let router = &self.target.live.router;
        let snapshot = router.catalog_snapshot();
        let lookup = self.target.lookup(&snapshot);
        let answer = router
            .access_groups
            .get_model_access_groups(&lookup, name.as_deref(), group.as_deref(), team.as_deref())
            .map_err(invalid)?;
        encode(&answer)
    }
    fn attributes(&self) -> PyResult<String> {
        // The public listings expand aliases and hide team names, unlike Router.model_list and model_names.
        let catalog = self.target.live.router.catalog_snapshot();
        let rows: Vec<_> = catalog.models.iter().map(DeploymentSpec::to_json).collect();
        encode(&(rows, &catalog.model_names, &self.settings.values))
    }
    fn set_model_list(&mut self, list: &str) -> PyResult<String> {
        self.target.edit(Edit::Set(decode(list)?))?;
        encode(&())
    }
    fn add_deployment(&mut self, deployment: &str) -> PyResult<String> {
        let spec = self.target.live.deployment(deployment)?;
        let result = self.target.edit(Edit::Add(spec))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }
    fn upsert_deployment(&mut self, deployment: &str) -> PyResult<String> {
        let spec = self.target.live.deployment(deployment)?;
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
        self.target.pending = changes.iter().cloned().collect();
        self.settings
            .update_settings(&mut self.target, &changes)
            .map_err(invalid)?;
        encode(&())
    }
    fn available_deployment(&self, py: Python<'_>, request: &str) -> PyResult<String> {
        let input = decode(request)?;
        let picker = Picker::new(self, input)?;
        py.detach(move || get_runtime().block_on(picker.select(true)))
    }
    fn aavailable_deployment<'py>(
        &self,
        py: Python<'py>,
        request: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let input = decode(request)?;
        let picker = Picker::new(self, input)?;
        future_into_py(py, picker.select(false))
    }
}
