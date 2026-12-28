use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::sections::{includes::IncludeError, settings::JsonValue};
use betterlite_server_management::bucket_config::error::BucketConfigError;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError::{PassThrough, Reload};
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_util::task::TaskTracker;

use super::environ::{Workers, restore_oidc_tokens};
use super::error::OverlayError;
use super::pass_through::{
    PassThroughInstaller, install_pass_through_endpoints, publish_pass_through,
    validate_db_endpoints,
};
use super::reload::{finish_reload, prepare_reload, reload_stores, resolve_reload};
use super::rows::{apply_db_rows, fetch_db_rows};
use super::runtime_sink::is_row_transport_failure;
use super::source::{ConfigSource, read_config};
use super::state::{OverlayDatabase, OverlayState, STORE_SECTIONS};
use super::tracebacks::follow_tracebacks;
use crate::background_jobs::register::reloads::storage_override;
use crate::deployment_sync::ports::{ConfigParamError, ConfigParams};

const RELOAD_ATTEMPTS: u32 = 3;

pub struct OverlayParts {
    pub state: Arc<Mutex<OverlayState>>,
    pub source: ConfigSource,
    pub database: Option<OverlayDatabase>,
    pub environment: Arc<Mutex<BTreeMap<String, String>>>,
    pub installer: Arc<dyn PassThroughInstaller>,
    pub workers: Arc<Workers>,
    // the stored environment_variables reach os.environ here, so the spend traceback policy is re-read after each write
    pub tracebacks: watch::Sender<TracebackPolicy>,
}

pub enum Mutation {
    Reload(oneshot::Sender<Result<ConfigWithBaseline, OverlayError>>),
    Serve(Vec<JsonValue>, oneshot::Sender<Result<(), OverlayError>>),
}

// LiteLLM's event loop runs a reload and a serve one after the other: one owned worker drains this queue, so no guard spans a read, a fetch, a lookup or an install.
pub struct OverlayPortAdapter {
    pub mutations: mpsc::Sender<Mutation>,
    pub tasks: TaskTracker,
}

impl OverlayPortAdapter {
    #[must_use]
    pub fn start(ctx: OverlayParts) -> Self {
        let (mutations, mut queue) = mpsc::channel(1);
        let tasks = TaskTracker::new();
        let _worker = tasks.spawn(async move {
            while let Some(mutation) = queue.recv().await {
                match mutation {
                    Mutation::Reload(reply) => drop(reply.send(run_reload(&ctx).await)),
                    Mutation::Serve(list, reply) => drop(reply.send(run_serve(&ctx, &list).await)),
                }
            }
        });
        Self { mutations, tasks }
    }
}

#[async_trait]
impl ConfigOverlayPort for OverlayPortAdapter {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        let (reply, answer) = oneshot::channel();
        let queued = self.mutations.send(Mutation::Reload(reply)).await;
        queued.map_err(|_closed| Reload)?;
        let outcome = answer.await.unwrap_or(Err(OverlayError::WorkerUnavailable));
        outcome.map_err(|error| port_error(&error, Reload))
    }

    async fn serve_pass_through_endpoints(
        &self,
        db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        let (reply, answer) = oneshot::channel();
        let mutation = Mutation::Serve(db_endpoints.to_vec(), reply);
        let queued = self.mutations.send(mutation).await;
        queued.map_err(|_closed| PassThrough)?;
        let outcome = answer.await.unwrap_or(Err(OverlayError::WorkerUnavailable));
        outcome.map_err(|error| port_error(&error, PassThrough))
    }
}

async fn run_reload(parts: &OverlayParts) -> Result<ConfigWithBaseline, OverlayError> {
    let state = parts.state.lock().await;
    let live = state.live_config();
    let policy = Arc::clone(&state.policy);
    drop(state);
    // Field writes bypass the overlay queue and can commit during either the row reads or secret lookups.
    for _ in 0..RELOAD_ATTEMPTS {
        let revision = policy.field_revision.load(Ordering::Acquire);
        let before = live.settings_snapshot().await;
        let mut staged = before.settings_snapshot().await;
        let finished = stage_reload(parts, &mut staged).await?;
        let mut config = live.lock().await;
        if policy.field_revision.load(Ordering::Acquire) != revision
            || settings_changed(&config, &before)
        {
            continue;
        }
        *config = staged;
        policy.publish(&config);
        return Ok(finished);
    }
    Err(OverlayError::ConcurrentChange)
}

pub(super) fn settings_changed(current: &ProxyConfigState, before: &ProxyConfigState) -> bool {
    current.store_model_in_db != before.store_model_in_db
        || current.config_file_path != before.config_file_path
        || STORE_SECTIONS
            .into_iter()
            .any(|section| current.settings_store(section) != before.settings_store(section))
        || current.snapshot != before.snapshot
}

struct OverlayConfigParams<'db>(&'db OverlayDatabase);

#[async_trait]
impl ConfigParams for OverlayConfigParams<'_> {
    async fn prefetch(&self, _names: &[&str]) {}

    async fn read(&self, name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        self.0
            .rows
            .config_param(name)
            .await
            .map_err(|source| ConfigParamError {
                name: name.to_owned(),
                source: Box::new(source),
            })
    }
}

fn flag_from_environment(name: &str, environment: &BTreeMap<String, String>) -> bool {
    let Some(text) = environment.get(name) else {
        return false;
    };
    match betterlite_env::flag(name, text) {
        Ok(Some(enabled)) => enabled,
        Ok(None) => false,
        Err(error) => {
            tracing::debug!(%error, "the store_model_in_db environment value is invalid");
            false
        }
    }
}

fn yaml_store_model_flag(
    staged: &ProxyConfigState,
    environment: &BTreeMap<String, String>,
) -> bool {
    let Some(JsonValue::String(value)) = staged.general_settings.get("store_model_in_db") else {
        return false;
    };
    match value.strip_prefix("os.environ/") {
        Some(name) => flag_from_environment(name, environment),
        None => matches!(
            betterlite_env::flag("general_settings.store_model_in_db", value),
            Ok(Some(true))
        ),
    }
}

async fn storage_enabled(
    staged: &ProxyConfigState,
    environment: &BTreeMap<String, String>,
    database: Option<&OverlayDatabase>,
) -> bool {
    if staged.store_model_in_db_enabled()
        || yaml_store_model_flag(staged, environment)
        || flag_from_environment("STORE_MODEL_IN_DB", environment)
    {
        return true;
    }
    let Some(database) = database else {
        return false;
    };
    storage_override(&OverlayConfigParams(database)).await
}

async fn stage_reload(
    parts: &OverlayParts,
    staged: &mut ProxyConfigState,
) -> Result<ConfigWithBaseline, OverlayError> {
    let initial = parts.environment.lock().await.clone();
    let file_config = read_config(&parts.source, &initial, &parts.workers).await?;
    reload_stores(staged, &file_config)?;
    let enabled = storage_enabled(staged, &initial, parts.database.as_ref()).await;
    staged.store_model_in_db = enabled;
    let stored = match parts.database.as_ref().filter(|_| enabled) {
        Some(backed) => Some((backed, fetch_db_rows(backed).await?)),
        None => None,
    };
    let mut shared = parts.environment.lock().await.clone();
    let mut state = parts.state.lock().await;
    let written = apply_db_rows(&mut state, staged, stored, &mut shared);
    let pending = prepare_reload(&mut state, staged, &file_config, &parts.source, &shared);
    drop(state);
    let merged = {
        let mut current = parts.environment.lock().await;
        current.extend(written);
        current.clone()
    };
    follow_tracebacks(&parts.tracebacks, &merged);
    let (resolved_config, oidc_cache) = resolve_reload(pending?, merged, &parts.workers).await?;
    let settled = parts.state.lock().await;
    restore_oidc_tokens(&settled.secrets.lookup, oidc_cache);
    drop(settled);
    Ok(finish_reload(staged, resolved_config))
}

// _serve_pass_through_endpoints, with the state guard gone before the installer runs
async fn run_serve(parts: &OverlayParts, endpoints: &[JsonValue]) -> Result<(), OverlayError> {
    let state = parts.state.lock().await;
    publish_pass_through(&state, endpoints).await?;
    drop(state);
    validate_db_endpoints(endpoints)?;
    install_pass_through_endpoints(endpoints, parts.installer.as_ref()).await
}

// The log keeps the typed cause but never the YAML source excerpt: a parser renders the neighboring lines, and a config file carries keys.
fn port_error(error: &OverlayError, step: ConfigOverlayPortError) -> ConfigOverlayPortError {
    let message = if let OverlayError::ConfigYaml { source, .. } = error {
        format!("{error}: {}", source.without_snippet())
    } else if let OverlayError::Includes(IncludeError::Yaml { path, source })
    | OverlayError::Bucket(BucketConfigError::Include(IncludeError::Yaml {
        path,
        source,
    })) = error
    {
        let file = path.display();
        let reason = source.without_snippet();
        format!("invalid YAML in config include {file}: {reason}")
    } else {
        error.to_string()
    };
    tracing::error!(error = %message, "the config overlay failed");
    if let OverlayError::Database { source } = error
        && is_row_transport_failure(source)
    {
        return ConfigOverlayPortError::DatabaseUnavailable;
    }
    step
}
