use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::{includes::IncludeError, settings::JsonValue};
use betterlite_env::EnvError;
use betterlite_secret_managers::secret_lookup::TokenScope;
use betterlite_server_management::bucket_config::error::BucketConfigError;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError::{PassThrough, Reload};
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_util::task::TaskTracker;

use super::environ::{ENVIRONMENT_PREFIX, Workers};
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
use crate::config_boot::raw_secret_manager::RawSecretManager;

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
        let startup = (!policy.seed.is_completed()).then_some(&before);
        let finished = stage_reload(parts, &mut staged, startup).await?;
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

async fn stage_reload(
    parts: &OverlayParts,
    staged: &mut ProxyConfigState,
    startup: Option<&ProxyConfigState>,
) -> Result<ConfigWithBaseline, OverlayError> {
    let initial = parts.environment.lock().await.clone();
    let file_config = read_config(&parts.source, &initial, &parts.workers).await?;
    let stored = match parts.database.as_ref().filter(|_| staged.store_model_in_db) {
        Some(backed) => Some((backed, fetch_db_rows(backed).await?)),
        None => None,
    };
    reload_stores(staged, &file_config)?;
    let mut shared = parts.environment.lock().await.clone();
    let mut state = parts.state.lock().await;
    let written = apply_db_rows(&mut state, staged, stored, &mut shared);
    // The queue serializes changes to settings, but bootstrap can await a manager or OIDC provider.
    let mut secrets = RawSecretManager {
        lookup: state.secrets.lookup.with_tokens(TokenScope::Shared),
        settings: state.secrets.settings.clone(),
        python_hooks: Arc::clone(&state.secrets.python_hooks),
    };
    drop(state);
    let pending = prepare_reload(&mut secrets, staged, &file_config, &parts.source, &shared).await;
    parts.state.lock().await.secrets.settings = secrets.settings;
    let preserved = startup.map(|before| (before, yaml_exports(staged, &written)));
    let merged = {
        let mut current = parts.environment.lock().await;
        current.extend(written);
        current.clone()
    };
    follow_tracebacks(&parts.tracebacks, &merged);
    let mut resolved_config = resolve_reload(pending?, &secrets.lookup, &merged).await?;
    if let Some((before, exports)) = preserved {
        keep_startup_references(before, &exports, &file_config, &mut resolved_config);
    }
    normalize_storage(staged, &mut resolved_config).map_err(|error| {
        OverlayError::SecretProjection {
            source: ConfigError::from(error),
        }
    })?;
    Ok(finish_reload(staged, resolved_config))
}

// Only a declared reference accepts environment flag spellings. Literal settings stay typed.
pub(crate) fn normalize_storage(
    staged: &ProxyConfigState,
    resolved: &mut ConfigMap,
) -> Result<(), EnvError> {
    let key = "store_model_in_db";
    if let Some(JsonValue::String(reference)) = staged.general_settings.get(key)
        && let Some(variable) = reference.strip_prefix(ENVIRONMENT_PREFIX)
        && let Some(value) = resolved
            .get_mut("general_settings")
            .and_then(|fields| fields.get_mut(key))
        && let JsonValue::String(text) = value
    {
        *value = JsonValue::Bool(betterlite_env::flag(variable, text)?.unwrap_or(false));
    }
    Ok(())
}

// The environment store contains the YAML exports and the names just written by the database.
fn yaml_exports<'config>(
    staged: &'config ProxyConfigState,
    written: &BTreeMap<String, String>,
) -> BTreeSet<&'config str> {
    staged
        .environment_variables
        .iter()
        .map(|(key, _)| key)
        .filter(|key| !written.contains_key(*key))
        .collect()
}

// Until the server mounts its policy, only the runtime values keep their pre-export resolutions.
fn keep_startup_references(
    before: &ProxyConfigState,
    exports: &BTreeSet<&str>,
    file: &ConfigMap,
    resolved: &mut ConfigMap,
) {
    for section in STORE_SECTIONS {
        let Some(store) = before.settings_store(section) else {
            continue;
        };
        let Some(JsonValue::Object(fields)) = file.get(section.name()) else {
            continue;
        };
        let Some(JsonValue::Object(runtime)) = resolved.get_mut(section.name()) else {
            continue;
        };
        for (key, declaration) in fields {
            if let Some(name) = declaration
                .as_str()
                .and_then(|text| text.strip_prefix(ENVIRONMENT_PREFIX))
                && exports.contains(name)
                && let Some(original) = store.get(key)
                && let Some(value) = runtime.get_mut(key)
            {
                value.clone_from(original);
            }
        }
    }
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
