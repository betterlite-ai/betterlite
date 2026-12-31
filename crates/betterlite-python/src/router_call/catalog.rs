mod edits;
mod request;
mod selection;
mod settings_target;
mod tests;
use self::edits::{Edit, Live};
use self::{selection::Picker, settings_target::Target};
use super::convert::{ConvertError, NativeErrorPayload as Payload, VALUE_ERROR};
use super::{endpoints::request::check_size, error::native, native::NativeRouter};
use crate::completion::setup::runtime_config;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::deployment_info::get_model_info;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::{aggregate::get_model_group_info, sources::GroupSources};
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router::strategy_dispatch::args::SelectorArgs;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use betterlite_router_ports::proxy_router::model_info::InstalledRouter;
use betterlite_router_ports::proxy_router::pre_call_inputs::{RouterParams, RouterTokenLimits};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_tokenizer::count::runtime::runtime_counter;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use pyo3::types::{PyAnyMethods as _, PyDict, PyModule, PyModuleMethods as _};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python, pyclass, pymethods};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, fmt::Display, sync::Arc, time::Duration};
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
        Python::try_attach(|py| {
            let key = Arc::as_ptr(&self.session).addr();
            let class = py.get_type::<NativeRouterCatalog>();
            if let Ok(cache) = class.getattr("_catalogs")
                && let Err(error) = cache.call_method1("pop", (key, py.None()))
            {
                error.write_unraisable(py, Some(&class));
            }
        });
    }
}
fn checked<T, E>(result: Result<T, E>) -> PyResult<T>
where
    E: Display,
{
    result.map_err(|error| {
        let message = format!("invalid router catalog input: {error}");
        native(Payload::plain(VALUE_ERROR, message))
    })
}
fn decode<T>(text: &str) -> Result<T, ConvertError>
where
    T: DeserializeOwned,
{
    check_size(text)?;
    serde_json::from_str(text).map_err(|source| ConvertError::Json { source })
}
fn encode<T>(answer: &T) -> Reply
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
fn build(router: &NativeRouter, initial: &str) -> PyResult<NativeRouterCatalog> {
    let services = &router.endpoints;
    let shared = checked(services.source.current())?;
    let mut settings = RouterRuntimeSettings {
        values: decode(initial)?,
        routing_groups_input: None,
    };
    if settings.values.is_empty() {
        settings.values = settings_target::startup(router, shared.settings.allowed_fails)?;
    }
    let source = Arc::clone(&services.source);
    let cost_snapshot = shared.lookup.model_cost.load();
    let env = shared.lookup.resolution(&cost_snapshot).environment;
    let session = &router.session;
    let client = Arc::new(session.client.clone());
    let counter = runtime_counter(&runtime_config(), &client, &session.catalog);
    let live = Live {
        // an environment-only lookup has no manager read, so its answer is ready at the first poll on any thread, runtime or not
        config: RouterConstruction::read(&SecretLookup::environment_only(), env)
            .now_or_never()
            .unwrap_or_default(),
        router: shared,
        counter: Arc::new(checked(counter)?),
        admission: Arc::new(Semaphore::new(4)),
        waiters: Semaphore::new(2),
        timeout: Duration::from_secs(10),
        services: Arc::clone(&services.fallbacks.services),
        limits: RouterTokenLimits {
            source: Arc::clone(&source),
        },
        params: RouterParams { source },
        timezones: TimeZoneDatabase::from_env(),
        new_id: || Uuid::new_v4().to_string(),
        clock: Arc::clone(&services.parts.completion.parts.clock),
        random: || checked(StdRng::try_from_rng(&mut SysRng)),
    };
    Ok(NativeRouterCatalog {
        target: Target::new(live)?,
        settings,
    })
}
type Reply = PyResult<String>;
type Awaitable<'py> = PyResult<Bound<'py, PyAny>>;
#[cfg_attr(test, mutants::skip)]
#[pymethods]
impl NativeRouterCatalog {
    #[new]
    #[pyo3(signature = (router, initial="{}"))]
    fn shared(py: Python<'_>, router: &NativeRouter, initial: &str) -> PyResult<Py<Self>> {
        let cache = py.get_type::<Self>().getattr("_catalogs")?;
        let key = Arc::as_ptr(&router.session).addr();
        if let Some(existing) = cache.call_method1("get", (key,))?.extract()? {
            return Ok(existing);
        }
        let catalog = Py::new(py, build(router, initial)?)?;
        let entry = cache.call_method1("setdefault", (key, catalog))?;
        entry.extract().map_err(PyErr::from)
    }
    fn model_list(&self, model_name: &str, team_id: &str) -> Reply {
        let [name, team] = [model_name, team_id].map(decode::<Option<String>>);
        let snapshot = self.target.data.live.router.catalog_snapshot();
        let db = self.target.data.lookup(&snapshot);
        let rows = checked(db.get_model_list(name?.as_deref(), team?.as_deref()))?;
        encode(&rows.iter().map(DeploymentSpec::to_json).collect::<Vec<_>>())
    }
    fn model_names(&self, team_id: &str) -> Reply {
        let team: Option<String> = decode(team_id)?;
        let snapshot = self.target.data.live.router.catalog_snapshot();
        let db = self.target.data.lookup(&snapshot);
        encode(&checked(db.get_model_names(team.as_deref()))?)
    }
    fn model_ids(&self, model_name: &str, exclude_team_models: &str) -> Reply {
        let name: Option<String> = decode(model_name)?;
        let snapshot = self.target.data.live.router.catalog_snapshot();
        let lookup = self.target.data.lookup(&snapshot);
        encode(&lookup.get_model_ids(name.as_deref(), decode(exclude_team_models)?))
    }
    fn has_model_id(&self, id: &str) -> Reply {
        let candidate: String = decode(id)?;
        let snapshot = self.target.data.live.router.catalog_snapshot();
        encode(&snapshot.id_index.contains_key(&candidate))
    }
    fn deployment(&self, model_id: &str) -> Reply {
        let key: String = decode(model_id)?;
        let snapshot = self.target.data.live.router.catalog_snapshot();
        let db = self.target.data.lookup(&snapshot);
        let row = checked(db.get_deployment(&key))?;
        encode(&row.map(DeploymentSpec::to_json))
    }
    fn model_info(&self, id: &str) -> Reply {
        let key: String = decode(id)?;
        let snapshot = self.target.data.live.router.catalog_snapshot();
        let catalog = CatalogSnapshot { catalog: &snapshot };
        let row = checked(get_model_info(&catalog, &key))?;
        encode(&row.map(DeploymentSpec::to_json))
    }
    fn model_group_info(&self, model_group: &str) -> Reply {
        let name: String = decode(model_group)?;
        let router = &self.target.data.live.router;
        let installed = InstalledRouter::new(router);
        let snapshot = &installed.snapshot;
        let catalog = CatalogSnapshot { catalog: snapshot };
        let (resolution, cost_map) = (&installed.resolution, &router.cost_map_snapshot());
        let sources = GroupSources {
            deployment_info: &installed.metadata(&catalog),
            providers: &ContextProviderResolver { resolution },
            parameters: &ChatParams {
                resolution,
                cost_map,
            },
            cost_map,
            fast_mode_catalog: &router.fast_mode,
        };
        let lookup = self.target.data.lookup(snapshot);
        let mut keys = ModelCostKeys::default();
        let result = get_model_group_info(&lookup, &sources, &name, &mut keys).now_or_never();
        let group = checked(result.ok_or("model group metadata is unavailable"))?;
        encode(&checked(group)?.map(|info| info.to_json()))
    }
    fn model_access_groups(
        &self,
        model_name: &str,
        model_access_group: &str,
        team_id: &str,
    ) -> Reply {
        let [name, key, id] =
            [model_name, model_access_group, team_id].map(decode::<Option<String>>);
        let router = &self.target.data.live.router;
        let snapshot = router.catalog_snapshot();
        let db = self.target.data.lookup(&snapshot);
        let groups = &router.access_groups;
        let rows =
            groups.get_model_access_groups(&db, name?.as_deref(), key?.as_deref(), id?.as_deref());
        encode(&checked(rows)?)
    }
    fn attributes(&self) -> Reply {
        let catalog = self.target.data.live.router.catalog_snapshot();
        let rows: Vec<_> = catalog.models.iter().map(DeploymentSpec::to_json).collect();
        encode(&(rows, &catalog.model_names, &self.settings.values))
    }
    fn set_model_list(&mut self, list: &str) -> Reply {
        self.target.edit(Edit::Set(decode(list)?))?;
        encode(&())
    }
    fn add_deployment(&mut self, deployment: &str) -> Reply {
        let spec = self.target.data.live.deployment(deployment)?;
        let result = self.target.edit(Edit::Add(spec))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }
    fn upsert_deployment(&mut self, deployment: &str) -> Reply {
        let spec = self.target.data.live.deployment(deployment)?;
        let result = self.target.edit(Edit::Upsert(spec))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }
    fn delete_deployment(&mut self, id: &str) -> Reply {
        let key = decode(id)?;
        let result = self.target.edit(Edit::Delete(key))?;
        encode(&result.as_ref().map(DeploymentSpec::to_json))
    }
    fn get_settings(&self) -> Reply {
        let mut view = self.target.view.clone();
        let state = self.target.dispatch.state();
        if let Some(SelectorArgs::Latency(args)) = state.selector.map(|row| row.args) {
            view.latency_routing_args = Some(encode(&settings_target::LatencyView(args))?);
        }
        encode(&self.settings.get_settings(&view))
    }
    fn update_settings(&mut self, pairs: &str) -> Reply {
        let changes: Vec<(String, JsonValue)> = decode(pairs)?;
        self.target.pending_args = changes
            .iter()
            .find(|(name, _)| name == "routing_strategy_args")
            .map(|(_, value)| value.clone());
        checked(self.settings.update_settings(&mut self.target, &changes))?;
        encode(&())
    }
    fn available_deployment(&self, py: Python<'_>, request: &str) -> Reply {
        let picker = Picker::new(self, decode(request)?)?;
        let selection = picker.select(true)?;
        py.detach(move || get_runtime().block_on(selection))
    }
    fn aavailable_deployment<'py>(&self, py: Python<'py>, request: &str) -> Awaitable<'py> {
        let input = decode(request)?;
        let picker = Picker::new(self, input)?;
        future_into_py(py, picker.select(false)?)
    }
}
