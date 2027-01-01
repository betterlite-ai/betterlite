use std::path::PathBuf;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_server::messages_call::steps::GATED_MOCK_PARAM_NAMES;
use betterlite_server::proxy_logging::state::install_semantic_filter;
use betterlite_server::state::shared::SharedCli;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::hooks::semantic_filter_proxy::startup::BlockSources;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use rust_decimal::Decimal;

use super::first::First;
use super::guardrails::StartupConfig;
use super::handoff::{Booted, Ending, started, stop_parts};
use super::jobs::Jobs;
use super::loading::{self, Loaded};
use super::model_sync::{ModelSyncParts, deployment};
use super::redis::{RedisSelection, Selecting, select_redis};
use super::scheduler::Registration;
use super::shared::{self, Shared};
use super::spend::{SpendInstall, install_spend_runtime};
use super::{
    Runner, Startup, boot, database, limiter, model_sync, non_llm, prometheus_directory, sync,
};
use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::guardrail_classes::mcp_ports::{McpFill, fill};
use crate::lifespan::ports::{Env, ModelInfoRefreshRequest};
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::started::model_sync::ModelSync;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::{transaction_buffer, warnings};

pub(super) struct Booting<'booting, 'inputs> {
    pub(super) runner: &'booting mut Runner<'inputs>,
    pub(super) opened: Option<OpenDatabase>,
    pub(super) registration: Registration,
}

// what start made before the Redis selection, read by serving and then moved into Started
pub(super) struct Assembled {
    pub(super) prometheus_directory: Option<PathBuf>,
    pub(super) shared: Shared,
    pub(super) loaded: Loaded,
    pub(super) agents: Arc<AgentRegistry>,
    pub(super) mcp: Arc<McpRegistry>,
    pub(super) config_sync: ConfigSync,
    pub(super) chat: ChatExecutor,
    pub(super) aws: Arc<AwsCredentialChain>,
    pub(super) process_environment: Env,
    pub(super) cli: SharedCli,
}

impl Booting<'_, '_> {
    // B8374's order, with load_config's steps before the database as in proxy_startup_event
    pub(super) async fn boot(&mut self, first: &First) -> Result<Startup, LifespanError> {
        let directory = prometheus_directory(&self.runner.inputs.environment);
        self.runner.early(directory.as_deref()).await?;
        let (config_path, cli, worker_prompt) = self.runner.configuration().await?;
        let resolved = shared::resolve(self.runner, config_path.as_deref()).await?;
        let shared = shared::shared(self.runner, first, &resolved, directory.as_deref())?;
        self.semantic_filter(&shared)?;
        boot::run(self.runner, config_path.as_deref()).await?;
        let startup = StartupConfig {
            path: config_path.as_deref(),
            resolved: &resolved,
            worker_prompt,
        };
        let (loaded, read) = loading::load(self.runner, first, &shared, startup).await?;
        // one store for the MCP registry built here and the config sync that writes stored rows into it
        let overrides = Arc::new(RuntimeOverrides::default());
        let non_llm = non_llm::load(
            &self.runner.inputs.config,
            config_path.as_deref(),
            &resolved,
            &shared.python_hooks,
            (&first.tasks, &overrides),
        )
        .await?;
        database::open(self.runner, first, &shared, &non_llm, &mut self.opened).await?;
        let built = self.build_model_sync(&resolved, &loaded)?;
        let synced = (&non_llm, overrides);
        let config_sync = sync::step(self, &shared, (&loaded, read), synced, &built).await?;
        let assembled = Assembled {
            prometheus_directory: directory,
            shared,
            loaded,
            agents: non_llm.agents,
            mcp: non_llm.mcp,
            config_sync,
            chat: resolved.chat,
            aws: Arc::new(resolved.aws),
            process_environment: resolved.references,
            cli,
        };
        Box::pin(self.finish(first, assembled, built)).await
    }

    fn semantic_filter(&self, shared: &Shared) -> Result<(), LifespanError> {
        let port = self.runner.inputs.semantic_filter.as_ref();
        let sources = BlockSources {
            secrets: Arc::clone(&shared.secrets),
            environment: self.runner.inputs.environment.clone(),
        };
        if let Some(slot) = port.and_then(|filter| filter.handoff(sources)) {
            install_semantic_filter(&shared.proxy_logging, slot)
                .map_err(|error| StepError::new("semantic_filter", error))?;
        }
        Ok(())
    }

    async fn finish(
        &mut self,
        first: &First,
        assembled: Assembled,
        built: ModelSyncParts,
    ) -> Result<Startup, LifespanError> {
        let (redis, ending, model_sync) = self.serving(first, &assembled, built).await?;
        limiter::install(self.runner, first, &assembled.shared)?;
        let environment = &self.runner.inputs.environment;
        let opened = self.opened.take();
        let (database, stop) = stop_parts(
            first,
            opened,
            ending,
            assembled.prometheus_directory,
            environment,
        );
        let mcp_reads = McpFill {
            registry: &assembled.mcp,
            database: database.as_ref(),
            auth_cache: &assembled.shared.auth_cache,
            config: &self.runner.inputs.config,
            tasks: &first.tasks,
        };
        fill(&first.mcp_reads, mcp_reads);
        let booted = Booted {
            loaded: assembled.loaded,
            redis,
            database,
            stop,
            agents: assembled.agents,
            mcp: assembled.mcp,
            config_sync: assembled.config_sync,
            model_sync,
            cli: assembled.cli,
        };
        Ok(Startup {
            started: started(first, assembled.shared, booted),
            chat: assembled.chat,
        })
    }

    fn build_model_sync(
        &self,
        resolved: &shared::Resolved,
        loaded: &Loaded,
    ) -> Result<ModelSyncParts, StepError> {
        model_sync::build(
            &self.runner.inputs.config,
            resolved,
            &loaded.values,
            self.opened.as_ref().map(|open| &open.handle),
        )
    }

    // proxy_startup_event's Redis selection, its transaction buffer check and then the mock testing warning
    async fn redis_selection(
        &self,
        first: &First,
        assembled: &Assembled,
    ) -> Result<RedisSelection, LifespanError> {
        let config = &self.runner.inputs.config;
        let coordination = self.runner.inputs.startup.coordination_settings(config)?;
        let selecting = Selecting {
            coordination: &coordination,
            database: self.opened.as_ref().map(|open| &open.handle),
            shared: &assembled.shared,
            cache: &assembled.loaded.cache,
            first,
            chat: &assembled.chat,
            tracebacks: &assembled.loaded.values.tracebacks,
        };
        let redis = select_redis(self.runner, &selecting).await?;
        // DBSpendUpdateWriter takes the same Redis and lock manager, before runtime() registers the spend jobs
        let install = SpendInstall {
            runner: self.runner,
            selecting: &selecting,
            redis: &redis,
            overrides: &assembled.config_sync.shared.runtime_overrides,
        };
        install_spend_runtime(&install)
            .await
            .map_err(|source| StepError::new("spend_runtime", source))?;
        transaction_buffer::check_transaction_buffer(&coordination, redis.buffer_presence())?;
        let mock = &config.sections.mock_testing_params;
        warnings::warn_mock_testing(mock, &GATED_MOCK_PARAM_NAMES);
        Ok(redis)
    }

    async fn serving(
        &mut self,
        first: &First,
        assembled: &Assembled,
        built: ModelSyncParts,
    ) -> Result<(RedisSelection, Ending, ModelSync), LifespanError> {
        let (shared, loaded) = (&assembled.shared, &assembled.loaded);
        let startup = self.runner.inputs.startup.as_ref();
        let config = &self.runner.inputs.config;
        let database = self.opened.as_ref().map(|open| &open.handle);
        let redis = self.redis_selection(first, assembled).await?;
        self.runner.semantic_filter().await?;
        let jwt_handler = startup
            .jwt_auth(&shared.auth_cache, config, Arc::clone(&assembled.agents))
            .await?;
        startup.prompt_injection(config).await?;
        let max_budget = startup.max_budget(config);
        if let Some(handle) = database.filter(|_| max_budget > Decimal::ZERO) {
            startup.proxy_budget(handle, config).await?;
            startup
                .warm_spend(handle, config, &shared.auth_cache)
                .await?;
        }
        startup_warnings(config, max_budget, database.is_some(), &redis);
        let model_sync = deployment::complete(self, assembled, built, &redis.leases).await;
        let jobs = Jobs {
            first,
            assembled,
            model: &model_sync,
            redis: &redis,
        };
        let model_info = runtime(self.runner, database, &jobs, &mut self.registration).await?;
        let ending = Ending {
            audit: Arc::clone(&loaded.audit),
            model_info,
            scheduler: self.registration.scheduler.clone(),
            heartbeat: self.registration.heartbeat.clone(),
            tracing: self.runner.tracing().await?,
            jwt_handler,
            deployment_sync: Arc::clone(&model_sync.deployment_sync),
            config_workers: Arc::clone(&loaded.config_workers),
        };
        Ok((redis, ending, model_sync))
    }
}

// proxy_startup_event's warnings about a budget without a database and fail_closed without Redis
fn startup_warnings(
    config: &Config,
    max_budget: Decimal,
    has_database: bool,
    redis: &RedisSelection,
) {
    warnings::warn_budget_without_db(max_budget, boot::database_presence(has_database));
    let fail_closed = config.sections.rate_limiter_settings.fail_closed;
    warnings::warn_fail_closed_without_redis(fail_closed, redis.usage_presence());
}

async fn runtime(
    runner: &Runner<'_>,
    database: Option<&DatabaseHandle>,
    jobs: &Jobs<'_>,
    registration: &mut Registration,
) -> Result<Option<ModelInfoRefresh>, LifespanError> {
    let (startup, config) = (runner.inputs.startup.as_ref(), &runner.inputs.config);
    let general_settings = if let Some(handle) = database {
        registration.register(startup, config, handle, jobs).await?;
        startup.default_team_budgets(handle, config).await?;
        let settings = startup.ui_settings(handle, config).await?;
        jobs.refresh_settings(settings).await
    } else {
        startup.general_settings_store(config)
    };
    startup.background_health_checks(database, config).await?;
    startup.adaptive_router_flusher().await?;
    let env = &runner.inputs.environment;
    let configured_refresh = startup.router_refresh(config, env).await?;
    let refresh = startup
        .model_info_refresh(ModelInfoRefreshRequest {
            config,
            env,
            refresh: configured_refresh,
            scheduler: registration.scheduler.as_deref(),
            general_settings,
        })
        .await?;
    let model_info = match refresh {
        ModelInfoRefresh::Disabled => None,
        other @ (ModelInfoRefresh::Proxy | ModelInfoRefresh::Private(_)) => Some(other),
    };
    if let Some(live) = registration.scheduler.as_deref() {
        let roi = &jobs.assembled.shared.roi;
        startup.roi_scheduled_sync(live, Arc::clone(roi)).await?;
    }
    Ok(model_info)
}
