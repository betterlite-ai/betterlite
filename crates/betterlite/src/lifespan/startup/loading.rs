use std::path::{Path, PathBuf};
use std::sync::Arc;

use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::proxy::ProxiedClient;
use betterlite_pyhost::json_values::JsonObject;
use betterlite_server::alerting::bindings::failure_alerts::{
    FailureAlertInputs, fill_failure_alerts,
};
use betterlite_server::routing::routing_value_store::apply_store_environment;
use betterlite_server::server::chat_setup::vertex_embedding::vertex_embedding_calls;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use super::Runner;
use super::first::First;
use super::guardrails::{self, Guardrails, StartupConfig};
use super::redis::redis_wiring;
use super::shared::{Resolved, Shared};
use crate::db_config_overlay::environ::Workers;
use crate::db_config_overlay::port::normalize_storage;
use crate::db_config_overlay::reload::{
    PendingReload, finish_reload, reload_stores, resolve_reload,
};
use crate::db_config_overlay::source::{ConfigSource, read_config};
use crate::db_config_overlay::state::PASS_THROUGH_ENDPOINTS;
use crate::db_object_sync::prompts::Prompts;
use crate::lifespan::config_load::alerting::apply_alerting;
use crate::lifespan::config_load::audit::AuditInputs;
use crate::lifespan::config_load::prompts::load_prompts;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::Env;
use crate::lifespan::router_boot::plugins::resolve_plugins;
use crate::lifespan::router_boot::{
    CacheBoot, CacheBootInputs, RouterBootError, RouterBootInputs, boot_cache, boot_router,
};
use crate::lifespan::sync_wiring::values::{SyncValues, sync_values};

pub(super) struct Loaded {
    pub(super) guardrails: Guardrails,
    pub(super) cache: CacheBoot,
    pub(super) audit: Arc<AuditService>,
    pub(super) prompts: Prompts,
    pub(super) proxy_config: Arc<ProxyConfigState>,
    pub(super) config_workers: Arc<Workers>,
    pub(super) values: SyncValues,
}

// The overlay builder needs the resolved routes. The settings stores come from Loaded.proxy_config.
pub(super) struct ConfigRead {
    pub(super) file: ConfigMap,
    pub(super) source: ConfigSource,
    // the path as the CLI gave it, for the pass-through routes registered from this file
    pub(super) config_file_path: Option<String>,
}

// load_config's lines: litellm_config_cache first, get_config's file state, the cache, alerting, the router, then the prompts
pub(super) async fn load(
    runner: &mut Runner<'_>,
    first: &First,
    shared: &Shared,
    startup: StartupConfig<'_>,
) -> Result<(Loaded, ConfigRead), LifespanError> {
    let settings = &runner.inputs.config;
    let param_cache = settings.sections.config_param_cache;
    let clock = Arc::clone(&first.clock);
    let values = sync_values(&settings.general_settings, param_cache, clock)?;
    let (config_state, read) =
        file_state(runner, &values, startup.path, &startup.resolved.references).await?;
    let cache = caches(runner, first, shared, &values, startup.resolved).await?;
    let audit = start_audit(runner, first, shared, &startup.resolved.chat.client).await?;
    apply_alerting(&runner.inputs.config, Arc::clone(&shared.proxy_logging))?;
    register_plugins(shared, config_state.as_ref())?;
    fill_alerts(runner, first, shared)?;
    let file = startup.path.map(Path::new);
    // LiteLLM builds its Router only in load_config, so `--model` without a config file keeps llm_router None
    if file.is_some() || startup.cli_model.is_none() {
        router(runner, shared, startup.resolved, &cache, file).await?;
    }
    let guardrails = guardrails::load(runner.inputs, first, shared, startup, &cache).await?;
    let prompts = load_prompts(&runner.inputs.config, file, Arc::clone(&shared.callbacks)).await?;
    let loaded = Loaded {
        guardrails,
        cache,
        audit,
        prompts,
        proxy_config: config_state,
        config_workers: Arc::clone(&values.workers),
        values,
    };
    Ok((loaded, read))
}

// load_config builds the Router here, and its Redis reads the REDIS_* names through get_secret, so the stores' map comes from the manager first
async fn router(
    runner: &mut Runner<'_>,
    shared: &Shared,
    resolved: &Resolved,
    cache: &CacheBoot,
    file: Option<&Path>,
) -> Result<(), LifespanError> {
    let timezones = runner.inputs.startup.timezones();
    let hooks = shared.python_hooks.as_ref();
    let plugins = resolve_plugins(&runner.inputs.config, hooks, file)
        .await
        .map_err(RouterBootError::from)?;
    apply_store_environment(&mut runner.inputs.config, &shared.live_secrets)
        .await
        .map_err(|error| StepError::new("routing_state_store", error))?;
    boot_router(RouterBootInputs {
        config: &mut runner.inputs.config,
        secrets: shared.secrets.as_ref(),
        references: &resolved.references,
        environment: &runner.inputs.environment,
        timezones: &timezones,
        client: &resolved.chat.client,
        cache,
        handle: shared.router.as_ref(),
        plugins,
    })
    .await?;
    Ok(())
}

// register_plugins_from_config: load_config registers the file's plugins right after setting alerting
fn register_plugins(shared: &Shared, config_state: &ProxyConfigState) -> Result<(), LifespanError> {
    let settings: JsonObject = config_state
        .general_settings
        .resolved()
        .into_iter()
        .collect();
    shared
        .plugins
        .replace_from_settings(&settings)
        .map_err(|error| StepError::new("register_plugins", error))?;
    Ok(())
}

// load_config sets alerting before _setup_prisma_client, so database_setup's health check reports through a filled slot
fn fill_alerts(runner: &Runner<'_>, first: &First, shared: &Shared) -> Result<(), LifespanError> {
    let inputs = FailureAlertInputs {
        logging: &shared.proxy_logging,
        environment: &runner.inputs.environment,
        tasks: &first.tasks,
        service_logging: None,
    };
    fill_failure_alerts(&first.failure_alerts, inputs)
        .map_err(|error| StepError::new("failure_alerts", error))?;
    Ok(())
}

async fn start_audit(
    runner: &Runner<'_>,
    first: &First,
    shared: &Shared,
    client: &ProxiedClient,
) -> Result<Arc<AuditService>, LifespanError> {
    let inputs = AuditInputs {
        config: &runner.inputs.config,
        environment: &runner.inputs.environment,
        secrets: Arc::clone(&shared.secrets),
        client: client.clone(),
        tasks: first.tasks.clone(),
        shutdown: first.health_cancel.child_token(),
        store_slot: Arc::clone(&first.store_slot),
        python_hooks: shared.python_hooks.as_ref(),
    };
    runner
        .inputs
        .startup
        .start_audit(inputs)
        .await
        .map_err(LifespanError::from)
}

// configuration already refused LITELLM_CONFIG_BUCKET_NAME, so the source has no bucket reader
async fn file_state(
    runner: &Runner<'_>,
    values: &SyncValues,
    config_path: Option<&str>,
    reference_environment: &Env,
) -> Result<(Arc<ProxyConfigState>, ConfigRead), LifespanError> {
    let path = config_path.map(PathBuf::from);
    let source = ConfigSource {
        config_file_path: path.clone(),
        bucket_reader: None,
    };
    let raw = read_config(&source, reference_environment, &values.workers)
        .await
        .map_err(|error| StepError::new("proxy_config", error))?;
    let sections = &runner.inputs.config.sections;
    let store = sections.model_public_settings.store_model_in_db;
    let mut state = ProxyConfigState::new(path.unwrap_or_default(), store);
    reload_stores(&mut state, &raw).map_err(|error| StepError::new("proxy_config", error))?;
    // start has no database-owned values yet, so the reload scrub gets an empty set
    let pending = PendingReload {
        config: raw,
        owned: Vec::new(),
    };
    let mut file = resolve_reload(pending, &runner.secrets, reference_environment)
        .await
        .map_err(|error| StepError::new("proxy_config", error))?;
    normalize_storage(&state, &mut file)?;
    let mut routes = finish_reload(&mut state, file).values;
    state.store_model_in_db = state.store_model_in_db_enabled();
    routes.retain(|section, _| section == "general_settings");
    if let Some(JsonValue::Object(general)) = routes.get_mut("general_settings") {
        general.retain(|key, _| key == PASS_THROUGH_ENDPOINTS);
    }
    let read = ConfigRead {
        file: routes,
        source,
        config_file_path: config_path.map(str::to_owned),
    };
    Ok((Arc::new(state), read))
}

async fn caches(
    runner: &Runner<'_>,
    first: &First,
    shared: &Shared,
    values: &SyncValues,
    resolved: &Resolved,
) -> Result<CacheBoot, LifespanError> {
    let config = &runner.inputs.config;
    let wiring = redis_wiring(config, Arc::clone(&shared.redis_factory))
        .map_err(|error| StepError::new("boot_cache", error))?;
    let spend_counter = Arc::clone(&first.spend_counter_cache);
    let cli_sso = Arc::clone(&first.cli_sso_cache);
    let config_cache = Arc::clone(&values.config_cache);
    let auth = Arc::clone(&shared.auth_cache.cache);
    let vertex = vertex_embedding_calls(config, &resolved.chat, &first.tasks, &resolved.aws)
        .map_err(|error| StepError::new("boot_cache", error))?;
    let cache = boot_cache(CacheBootInputs {
        vertex,
        client: &resolved.chat.client,
        config,
        secrets: shared.secrets.as_ref(),
        references: &resolved.references,
        environment: &runner.inputs.environment,
        live_secrets: &shared.live_secrets,
        usage_redis: None,
        attach: CacheAttachTargets {
            spend_counter,
            cli_sso,
            config: config_cache,
            auth,
        },
        wiring: Arc::new(wiring),
        router: Arc::clone(&shared.router),
        clock: Arc::clone(&first.clock),
    })
    .await?;
    Ok(cache)
}
