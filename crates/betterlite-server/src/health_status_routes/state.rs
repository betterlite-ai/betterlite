use std::sync::Arc;

use betterlite_config::sections::health_probe_policy::Settings as ProbePolicy;
use betterlite_db::health_check_rows::HealthCheckRows;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};
use serde_json::Number;
use tokio_util::task::TaskTracker;

use crate::health_access_and_connections::visibility::{HealthRouter, LiveRouter, LookupFailure};
use crate::health_cycle::ports::ProviderHealth;
use crate::model_deprecation::clock::UtcClock;
use crate::proxy_router::handle::RouterHandle;
use betterlite_router::model_group_lookups::access_groups::{AccessGroupMap, AccessGroups};

// health_check_details: whether a probe's endpoint rows keep the approved detail fields
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DetailVisibility {
    #[default]
    Hidden,
    Shown,
}

// use_background_health_checks: answer from the cache the background loop fills, or probe live
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HealthCheckSource {
    #[default]
    Live,
    Background,
}

// skip_disabled_models: leave a deployment that opted out in model_info out of a probe
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SkipDisabledModels {
    #[default]
    Keep,
    Skip,
}

// health_check_results as the background loop leaves it: the four keys GET /health answers from the cache
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthCheckResults {
    pub healthy_endpoints: Vec<JsonObject>,
    pub unhealthy_endpoints: Vec<JsonObject>,
    pub healthy_count: usize,
    pub unhealthy_count: usize,
}

impl HealthCheckResults {
    // _perform_health_check_and_save's return value, in LiteLLM's key order
    #[must_use]
    pub fn to_json(&self) -> JsonObject {
        let mut result = JsonObject::new();
        result.insert(
            "healthy_endpoints".to_owned(),
            Json::List(
                self.healthy_endpoints
                    .iter()
                    .cloned()
                    .map(Json::Object)
                    .collect(),
            ),
        );
        result.insert(
            "unhealthy_endpoints".to_owned(),
            Json::List(
                self.unhealthy_endpoints
                    .iter()
                    .cloned()
                    .map(Json::Object)
                    .collect(),
            ),
        );
        result.insert(
            "healthy_count".to_owned(),
            Json::Number(Number::from(self.healthy_count)),
        );
        result.insert(
            "unhealthy_count".to_owned(),
            Json::Number(Number::from(self.unhealthy_count)),
        );
        result
    }
}

// The cache the background loop fills; snapshot takes no lock of the server's and copies what it answers
pub trait HealthResultsSource: Send + Sync {
    fn snapshot(&self) -> HealthCheckResults;
}

// The cycle's random source, injected by the server: each request draws the generator its probes use
pub trait RandomSource: Send + Sync {
    fn generator(&self) -> Result<StdRng, SysError>;
}

// The server's source: a generator seeded from the operating system's entropy
pub struct SystemRandom;

impl RandomSource for SystemRandom {
    fn generator(&self) -> Result<StdRng, SysError> {
        StdRng::try_from_rng(&mut SysRng)
    }
}

// The router crate's provider hook, shared by the cycle catalog and the lookup it builds
pub type InferredProvider = dyn Fn(&str) -> Option<String> + Send + Sync;

// The router's catalog, owned so the state stays 'static: the handle is read into a snapshot for each cycle
#[derive(Clone)]
pub struct CycleCatalog {
    pub handle: Arc<CatalogHandle>,
    pub aliases: Arc<AliasMap>,
    pub routing_groups: Arc<RoutingGroupIndex>,
    pub inferred_provider: Arc<InferredProvider>,
}

// B4443's cycle dependencies, injected as the server holds them
#[derive(Clone)]
pub struct HealthCycleState {
    pub provider: Arc<dyn ProviderHealth>,
    pub models: Arc<ModelCatalog>,
    pub policy: ProbePolicy,
    pub catalog: Option<CycleCatalog>,
    pub random: Arc<dyn RandomSource>,
}

// What LiteLLM's health endpoints read from proxy_server globals, handed in by the server that owns them
#[derive(Clone)]
pub struct HealthStatusState {
    pub deployments: Option<Arc<Vec<DeploymentSpec>>>,
    pub router: Option<Arc<dyn HealthRouter>>,
    pub user_model: Option<String>,
    pub health_check_details: DetailVisibility,
    pub health_check_concurrency: Option<usize>,
    pub use_background_health_checks: HealthCheckSource,
    pub skip_disabled_models: SkipDisabledModels,
    pub results: Arc<dyn HealthResultsSource>,
    pub rows: Option<Arc<HealthCheckRows>>,
    pub clock: Arc<dyn UtcClock + Send + Sync>,
    pub tasks: TaskTracker,
    pub cycle: HealthCycleState,
}

#[derive(Clone)]
pub(crate) struct LiveHealth {
    pub(crate) router: Arc<RouterHandle>,
    pub(crate) identity_field: String,
}

impl LiveHealth {
    // A mounting-specific key keeps caller fields from choosing a credential slot.
    fn identify(&self, deployment: &mut DeploymentSpec) {
        if let Some(id) = deployment.id().map(str::to_owned) {
            let params = &mut deployment.litellm_params;
            // Textract signs with the selected snapshot, including rows registered after startup.
            let identity = if text(params, "model")
                .is_some_and(|model| model.starts_with("aws_textract/"))
                || text(params, "custom_llm_provider") == Some("aws_textract")
            {
                Json::Object(params.clone())
            } else {
                Json::Text(id)
            };
            params.insert(self.identity_field.clone(), identity);
        }
    }

    // Pin visibility, target resolution and dependency probes to the same request snapshot.
    pub(super) fn refresh(&self, state: &mut HealthStatusState) -> Result<(), LookupFailure> {
        let Some(router) = self.router.get() else {
            return Ok(());
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        state.cycle.models = Arc::clone(&router.lookup.model_cost.load().catalog);
        let catalog = CycleCatalog {
            handle: Arc::new(CatalogHandle::new(snapshot)),
            aliases: Arc::new(indexes.aliases.clone()),
            routing_groups: Arc::new(indexes.routing_groups.clone()),
            inferred_provider: Arc::new(move |model: &str| (router.inferred)(model)),
        };
        state.cycle.catalog = Some(catalog.clone());
        let view = Snapshot {
            catalog,
            access: AccessGroups::default(),
        };
        let mut rows = view.get_model_list(None, None)?;
        for row in &mut rows {
            self.identify(row);
        }
        state.deployments = Some(Arc::new(rows));
        state.router = Some(Arc::new(view));
        Ok(())
    }
}

struct Snapshot {
    catalog: CycleCatalog,
    access: AccessGroups,
}

impl Snapshot {
    fn with_view<F, T>(&self, read: F) -> T
    where
        F: FnOnce(LiveRouter<'_>) -> T,
    {
        read(LiveRouter {
            catalog: &self.catalog.handle,
            model_group_alias: &self.catalog.aliases,
            routing_groups: &self.catalog.routing_groups,
            access_groups: &self.access,
            inferred_provider: self.catalog.inferred_provider.as_ref(),
        })
    }
}

impl HealthRouter for Snapshot {
    fn get_deployment(&self, id: &str) -> Result<Option<DeploymentSpec>, LookupFailure> {
        self.with_view(|view| view.get_deployment(id))
    }

    fn get_model_list(
        &self,
        name: Option<&str>,
        team: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, LookupFailure> {
        self.with_view(|view| view.get_model_list(name, team))
    }

    fn get_model_names(&self, team: Option<&str>) -> Result<Vec<String>, LookupFailure> {
        self.with_view(|view| view.get_model_names(team))
    }

    fn get_model_access_groups(&self) -> Result<AccessGroupMap, LookupFailure> {
        self.with_view(|view| view.get_model_access_groups())
    }
}

// Connection tests must only get the identity of the row selected by the authorized lookup.
impl HealthRouter for LiveHealth {
    fn get_deployment(&self, id: &str) -> Result<Option<DeploymentSpec>, LookupFailure> {
        let Some(router) = self.router.get() else {
            return Ok(None);
        };
        let mut found = router.get_deployment(id)?;
        if let Some(row) = &mut found {
            self.identify(row);
        }
        Ok(found)
    }
    fn get_model_list(
        &self,
        name: Option<&str>,
        team: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, LookupFailure> {
        let Some(router) = self.router.get() else {
            return Ok(Vec::new());
        };
        let mut rows = router.get_model_list(name, team)?;
        for row in &mut rows {
            self.identify(row);
        }
        Ok(rows)
    }
    fn get_model_names(&self, team: Option<&str>) -> Result<Vec<String>, LookupFailure> {
        let Some(router) = self.router.get() else {
            return Ok(Vec::new());
        };
        router.get_model_names(team)
    }
    fn get_model_access_groups(&self) -> Result<AccessGroupMap, LookupFailure> {
        let Some(router) = self.router.get() else {
            return Ok(AccessGroupMap::new());
        };
        router.get_model_access_groups()
    }
}
