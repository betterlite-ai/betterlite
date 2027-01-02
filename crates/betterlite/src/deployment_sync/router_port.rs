use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Arguments;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::error::CatalogError;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router_ports::proxy_router::construction::NoFetchError;
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::routing::strategy_registration::{
    LiveStrategies, catalog as strategies, catalog_work,
};
use betterlite_server::state::shared::StrategiesSlot;
use jiff::tz::TimeZoneDatabase;
use thiserror::Error;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::block_in_place;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::ports::{DeploymentRouter, RouterBuild};
use crate::db_object_sync::search_tools::config::ConfigSearchTool;

mod build;
mod catalog;
mod settings;
mod tests;

#[derive(Debug, Error)]
enum UpsertError {
    #[error("strategy admission failed: {0}")]
    Rejected(#[from] strategies::CatalogError),
    #[error(transparent)]
    Invalid(#[from] InvalidDeployment),
    #[error(transparent)]
    Catalog(#[from] CatalogError<NoFetchError>),
}

#[derive(Default)]
struct Admission {
    strategies: strategies::Admission,
    rejection: Mutex<Option<UpsertError>>,
}

impl Admission {
    fn admit(
        &self,
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<(), InvalidDeployment> {
        if let Err(source) = self.strategies.admit(live, published, spec) {
            // The updater consumes InvalidDeployment during rollback. Keep the original cause until that finishes.
            self.rejection
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert(UpsertError::Rejected(source));
            return Err(InvalidDeployment::Rejected {
                message: "strategy admission failed".to_owned(),
            });
        }
        Ok(())
    }
}

fn upsert_target(
    port: &HandleRouter,
    deployment: JsonObject,
) -> Result<Option<(Arc<ProxyRouter>, DeploymentSpec)>, UpsertError> {
    let Some(parts) = split_deployment(deployment) else {
        return Ok(None);
    };
    let spec = DeploymentSpec::new(
        parts.model_name,
        parts.litellm_params,
        parts.model_info,
        parts.extra,
        || Uuid::new_v4().to_string(),
    )?;
    let Some(router) = port.handle.get() else {
        let id = spec.id().unwrap_or_default();
        tracing::debug!(id, "no router is installed; skipping the deployment upsert");
        return Ok(None);
    };
    Ok(Some((router, spec)))
}

async fn upsert_row(port: &HandleRouter, deployment: JsonObject) -> Result<bool, UpsertError> {
    let Some((router, spec)) = upsert_target(port, deployment)? else {
        return Ok(false);
    };
    let mut admission = Admission::default();
    if let Some(live) = port.strategies.get() {
        admission.strategies =
            strategies::Admission::prefetch(live, &router.catalog_snapshot(), &spec).await?;
    }
    let owned = port.clone();
    let commit = move || catalog::commit_upsert(&owned, &router, spec, admission);
    match &port.tasks {
        Some(tasks) => catalog_work(tasks, commit).await?,
        None => reconcile(commit),
    }
}

fn commit_immediate(
    port: &HandleRouter,
    router: &ProxyRouter,
    spec: DeploymentSpec,
) -> Result<bool, UpsertError> {
    let mut admission = Admission::default();
    if let Some(live) = port.strategies.get() {
        let Some(ready) =
            strategies::Admission::immediate(live, &router.catalog_snapshot(), &spec)?
        else {
            tracing::warn!("the deployment needs asynchronous secret resolution; skipping it");
            return Ok(false);
        };
        admission.strategies = ready;
    }
    catalog::commit_upsert(port, router, spec, admission)
}

fn upsert_failed(error: UpsertError) -> bool {
    tracing::warn!(%error, "the deployment could not be upserted");
    false
}

// A catalog write must finish in order. Let the proxy runtime hand off its worker while it runs.
fn reconcile<T, F: FnOnce() -> T>(write: F) -> T {
    if Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread)
    {
        return block_in_place(write);
    }
    write()
}

// Boot installs the catalog before the server can build strategies over it.
#[derive(Clone, Copy)]
pub struct RouterSlots<'slots> {
    pub handle: &'slots Arc<RouterHandle>,
    pub strategies: &'slots StrategiesSlot,
}

#[derive(Clone)]
pub struct HandleRouter {
    handle: Arc<RouterHandle>,
    strategies: StrategiesSlot,
    pub(crate) tasks: Option<TaskTracker>,
    // Database overrides can change between syncs, so each operation needs a fresh snapshot.
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    secrets: SecretLookup,
    timezones: TimeZoneDatabase,
    lookups: SelfHostedLookups,
}

impl HandleRouter {
    #[must_use]
    pub fn new(
        slots: RouterSlots<'_>,
        environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
        secrets: SecretLookup,
        timezones: TimeZoneDatabase,
        lookups: SelfHostedLookups,
    ) -> Self {
        Self {
            handle: Arc::clone(slots.handle),
            strategies: Arc::clone(slots.strategies),
            tasks: None,
            environment,
            secrets,
            timezones,
            lookups,
        }
    }

    fn environment_snapshot(&self, operation: Arguments<'_>) -> Option<BTreeMap<String, String>> {
        match self.environment.try_lock() {
            Ok(environment) => Some(environment.clone()),
            Err(error) => {
                tracing::error!(error = ?error, "the shared environment is busy; skipped {operation}");
                None
            }
        }
    }
}

#[rustfmt::skip]
#[async_trait]
impl DeploymentRouter for HandleRouter {
    fn exists(&self) -> bool {
        self.handle.get().is_some()
    }

    fn model_ids(&self) -> BTreeSet<String> {
        let Some(router) = self.handle.get() else {
            return BTreeSet::new();
        };
        router.catalog_snapshot().id_index.keys().cloned().collect()
    }

    fn db_model(&self, id: &str) -> Option<bool> {
        let router = self.handle.get()?;
        let catalog = router.catalog_snapshot();
        let deployment = catalog.models.get(*catalog.id_index.get(id)?)?;
        Some(matches!(deployment.model_info.get("db_model"), Some(Json::Bool(true))))
    }

    async fn build(&self, build: RouterBuild) {
        let Some(environment) = self.environment_snapshot(format_args!("build router")) else { return };
        build::build_router(&self.handle, build, &environment, &self.secrets, &self.lookups).await;
    }

    fn set_search_tools(&self, tools: Vec<ConfigSearchTool>) {
        build::replace_search_tools(&self.handle, &tools);
    }

    fn upsert_deployment(&self, deployment: JsonObject) -> bool {
        catalog::upsert_live(self, deployment).unwrap_or_else(upsert_failed)
    }

    async fn upsert_row(&self, deployment: JsonObject) -> bool {
        upsert_row(self, deployment).await.unwrap_or_else(upsert_failed)
    }

    fn delete_deployment(&self, id: &str) {
        reconcile(|| catalog::delete_live(self, id));
    }

    fn with_settings_target(
        &self,
        apply: &mut dyn FnMut(&mut dyn RouterSettingsTarget) -> Result<(), RouterSettingsError>,
    ) -> Result<(), RouterSettingsError> {
        let Some(router) = self.handle.get() else {
            return Ok(());
        };
        let mut target = settings::LiveSettingsTarget { router: router.as_ref() };
        apply(&mut target)
    }
}

pub(super) struct DeploymentParts {
    pub(super) model_name: String,
    pub(super) litellm_params: JsonObject,
    pub(super) model_info: JsonObject,
    pub(super) extra: JsonObject,
}

// A model_list entry: the three fields add_deployment reads, the remaining keys kept as the deployment's extra data.
#[rustfmt::skip]
pub(super) fn split_deployment(mut deployment: JsonObject) -> Option<DeploymentParts> {
    let model_name = take_text(&mut deployment, "model_name")?;
    let litellm_params = take_object(&mut deployment, "litellm_params", true)?;
    let model_info = take_object(&mut deployment, "model_info", false)?;
    Some(DeploymentParts { model_name, litellm_params, model_info, extra: deployment })
}

#[rustfmt::skip]
fn take_text(deployment: &mut JsonObject, field: &str) -> Option<String> {
    match deployment.shift_remove(field) {
        Some(Json::Text(text)) => Some(text),
        Some(_other) => { tracing::warn!(field, "a deployment field is not a string"); None }
        None => { tracing::warn!(field, "a deployment field is missing"); None }
    }
}

#[rustfmt::skip]
fn take_object(deployment: &mut JsonObject, field: &str, required: bool) -> Option<JsonObject> {
    match deployment.shift_remove(field) {
        Some(Json::Object(object)) => Some(object),
        None | Some(Json::Null) if !required => Some(JsonObject::new()),
        other => { reject_object(field, other.as_ref()); None }
    }
}

#[rustfmt::skip]
fn reject_object(field: &str, value: Option<&Json>) {
    match value {
        None => tracing::warn!(field, "a deployment field is missing"),
        Some(_other) => tracing::warn!(field, "a deployment field is not an object"),
    }
}

#[rustfmt::skip]
pub(super) fn invalidate_router_caches(router: &ProxyRouter) {
    router.group_info.clear();
    router.access_groups.clear();
    router.live_snapshot().clear_caches();
}
