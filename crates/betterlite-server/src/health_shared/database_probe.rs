use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use betterlite_config::sections::health_probe_policy::deployment::Deployment;
use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::probe::writer_select_one;
use betterlite_db::postgres_store::deadline::within_deadline;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::ptu::store::sleeper::Sleeper;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use serde_json::Number;
use tokio::time::{Instant, sleep};
use tokio_util::task::TaskTracker;

use crate::health_cycle::catalog::HealthCatalog;
use crate::health_cycle::cycle::{HealthCheckRequest, HealthCycleDeps, perform_health_check};
use crate::health_cycle::endpoints::{HealthCheckResult, separate_results};
use crate::health_cycle::ports::ProbeFailure;
use crate::health_cycle::probe::ProbeOutcome;
use crate::health_probe_settings::model_info::CatalogModelInfo;
use crate::health_probe_settings::targeting::{
    filter_deployments_by_id, filter_to_model_groups, health_check_eligible,
};
use crate::health_readiness::shutdown_state::ShutdownState;
use crate::health_status_routes::state::{CycleCatalog, HealthCycleState, LiveHealth};

use super::background::DeploymentSource;
use super::error::SharedHealthError;
use super::probe::{SharedHealthProbe, SharedProbeCall};

mod tests;

const NO_DATABASE_MESSAGE: &str =
    "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";
const RANDOM_FAILED_MESSAGE: &str = "the health check random source failed";
// ShutdownState offers no notification, so the sleeper reads it as often as its own drain poll does
const SHUTDOWN_POLL: Duration = Duration::from_millis(100);

pub struct DatabaseHealthProbe {
    pub database: Option<Arc<PostgresStore>>,
    pub cycle: Arc<ArcSwap<HealthCycleState>>,
    pub tasks: TaskTracker,
    pub deadline_seconds: f64,
}

impl DatabaseHealthProbe {
    pub async fn database_ready(&self) -> Result<(), ProbeFailure> {
        let Some(pool) = self.database.as_ref().and_then(|store| store.pool.as_ref()) else {
            return Err(ProbeFailure::internal(NO_DATABASE_MESSAGE.to_owned()));
        };
        let checked = within_deadline(
            "database health",
            self.deadline_seconds,
            writer_select_one(pool),
        )
        .await;
        match checked {
            Ok(result) => result.map_err(|source| ProbeFailure::internal(source.to_string())),
            Err(expired) => Err(ProbeFailure::internal(expired.to_string())),
        }
    }
}

#[async_trait]
impl SharedHealthProbe for DatabaseHealthProbe {
    async fn probe(
        &self,
        call: SharedProbeCall<'_>,
    ) -> Result<HealthCheckResult, SharedHealthError> {
        let cycle = self.cycle.load_full();
        let loaded = cycle
            .catalog
            .as_ref()
            .map(|catalog| catalog.handle.load_full());
        let lookup = cycle_lookup(&cycle, loaded.as_ref());
        let models = CatalogModelInfo {
            catalog: cycle.models.as_ref(),
        };
        let Ok(mut random) = cycle.random.generator() else {
            return Ok(random_failure(call));
        };
        let deps = HealthCycleDeps {
            provider: cycle.provider.as_ref(),
            models: &models,
            policy: &cycle.policy,
            random: &mut random,
            tasks: &self.tasks,
        };
        let request = HealthCheckRequest {
            model_list: call.models,
            model: None,
            model_id: None,
            team_id: None,
            cli_model: None,
            details: call.details,
            max_concurrency: call.max_concurrency,
            skip_disabled: call.skip_disabled,
            lookup: lookup.as_ref(),
            instrumentation: call.instrumentation,
        };
        perform_health_check(request, deps)
            .await
            .map_err(SharedHealthError::Cycle)
    }
}

fn cycle_lookup<'state, 'loaded>(
    state: &'state HealthCycleState,
    loaded: Option<&'loaded Arc<DeploymentCatalog>>,
) -> Option<HealthCatalog<'loaded>>
where
    'state: 'loaded,
{
    let catalog = state.catalog.as_ref()?;
    Some(HealthCatalog {
        catalog: loaded?.as_ref(),
        model_group_alias: catalog.aliases.as_ref(),
        routing_groups: catalog.routing_groups.as_ref(),
        inferred_provider: catalog.inferred_provider.as_ref(),
    })
}

fn random_failure(call: SharedProbeCall<'_>) -> HealthCheckResult {
    let eligible =
        filter_deployments_by_id(&health_check_eligible(call.models, call.skip_disabled));
    let failure = ProbeFailure::internal(RANDOM_FAILED_MESSAGE.to_owned());
    let outcomes = vec![ProbeOutcome::Raised(failure); eligible.len()];
    separate_results(&eligible, &outcomes, call.details)
}

// The loop reads its deployment list before calling the probe. Bind both reads to one router snapshot.
pub(crate) struct RouterDeployments {
    pub(crate) live: LiveHealth,
    pub(crate) cycle: Arc<ArcSwap<HealthCycleState>>,
    pub(crate) configured: BTreeMap<String, JsonObject>,
}

impl DeploymentSource for RouterDeployments {
    fn snapshot(&self) -> Option<Vec<DeploymentSpec>> {
        let router = self.live.router.get()?;
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let mut cycle = self.cycle.load_full();
        let state = Arc::make_mut(&mut cycle);
        let groups = state.policy.model_groups.as_ref();
        let mut rows = filter_to_model_groups(&snapshot.models, groups);
        let field = (self.live.next_id)().to_string();
        for row in &mut rows {
            let Some(id) = row.id().map(str::to_owned) else {
                continue;
            };
            if let Some(settings) = self.configured.get(&id) {
                for (key, value) in settings {
                    row.model_info
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
            row.litellm_params.insert(field.clone(), Json::Text(id));
        }
        if groups.is_some() && health_check_eligible(&rows, true).is_empty() {
            tracing::warn!(
                ?groups,
                "background_health_check_model_groups matched no deployments"
            );
        }
        state.models = Arc::clone(&router.lookup.model_cost.load().catalog);
        let catalog = CycleCatalog {
            handle: Arc::new(CatalogHandle::new(snapshot)),
            aliases: Arc::new(indexes.aliases.clone()),
            routing_groups: Arc::new(indexes.routing_groups.clone()),
            inferred_provider: Arc::new(move |model| (router.inferred)(model)),
        };
        state.provider = (self.live.bind)(field, catalog.clone());
        state.catalog = Some(catalog);
        self.cycle.store(cycle);
        Some(rows)
    }
}

// RouterParts retains id and access groups only. Join the other configured model_info fields by id, never by live row position.
pub(crate) fn configured_probes(config: &Config) -> BTreeMap<String, JsonObject> {
    let ids = generated_ids(config);
    let declarations = &config.sections.health_probe_policy.deployments;
    config
        .model_list
        .iter()
        .zip(declarations)
        .enumerate()
        .filter_map(|(index, (row, settings))| {
            let id = row
                .model_info
                .id
                .as_ref()
                .or_else(|| ids.get(index)?.as_ref())?;
            Some((id.clone(), probe_fields(settings)))
        })
        .collect()
}

fn probe_fields(settings: &Deployment) -> JsonObject {
    let mut fields = token_settings(settings);
    for (key, value) in [
        ("mode", &settings.mode),
        ("health_check_model", &settings.model),
        ("health_check_reasoning_effort", &settings.reasoning_effort),
        ("health_check_voice", &settings.voice),
    ] {
        if let Some(text) = value {
            fields.insert(key.to_owned(), Json::Text(text.clone()));
        }
    }
    if let Some(params) = &settings.params {
        fields.insert(
            "health_check_params".to_owned(),
            Json::Object(params.clone()),
        );
    }
    if let Some(timeout) = settings.timeout.and_then(Number::from_f64) {
        fields.insert("health_check_timeout".to_owned(), Json::Number(timeout));
    }
    if let Some(disabled) = settings.background_disabled {
        fields.insert(
            "disable_background_health_check".to_owned(),
            Json::Bool(disabled),
        );
    }
    fields
}

fn token_settings(settings: &Deployment) -> JsonObject {
    let mut fields = JsonObject::new();
    for (key, count) in [
        ("health_check_max_tokens", settings.max_tokens),
        (
            "health_check_max_tokens_reasoning",
            settings.max_tokens_reasoning,
        ),
        (
            "health_check_max_tokens_non_reasoning",
            settings.max_tokens_non_reasoning,
        ),
    ] {
        if let Some(tokens) = count {
            fields.insert(key.to_owned(), Json::Number(Number::from(tokens)));
        }
    }
    if let Some(supports) = settings.supports_max_tokens {
        fields.insert(
            "health_check_supports_max_tokens".to_owned(),
            Json::Bool(supports),
        );
    }
    fields
}

// The loop's wait between cycles: a started shutdown cuts it short and closes the loop's tracker, so the loop ends instead of starting another cycle
pub struct ShutdownSleeper {
    pub shutdown: Arc<ShutdownState>,
    pub server: TaskTracker,
    pub tasks: TaskTracker,
}

impl Sleeper for ShutdownSleeper {
    fn sleep(&mut self, duration: Duration) -> impl Future<Output = ()> + Send {
        let shutdown = Arc::clone(&self.shutdown);
        let server = self.server.clone();
        let tasks = self.tasks.clone();
        async move {
            let started = Instant::now();
            while !shutdown.is_shutting_down() && !server.is_closed() {
                let step = duration
                    .saturating_sub(started.elapsed())
                    .min(SHUTDOWN_POLL);
                if step.is_zero() {
                    return;
                }
                sleep(step).await;
            }
            tasks.close();
        }
    }
}
