use std::path::PathBuf;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_models::source::CatalogProvenance;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_server::messages_call::steps::GATED_MOCK_PARAM_NAMES;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use chrono::Utc;
use rust_decimal::Decimal;

use super::first::First;
use super::handoff::{Booted, Ending, started, stop_parts};
use super::loading::{self, Loaded};
use super::model_sync::ModelSyncParts;
use super::redis::{RedisSelection, Selecting, select_redis};
use super::shared::{self, Shared};
use super::{
    Runner, Startup, boot, database, limiter, model_sync, non_llm, prometheus_directory, sync,
};
use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::ModelInfoRefreshRequest;
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::started::model_sync::ModelSync;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::{transaction_buffer, warnings};

pub(super) struct Booting<'booting, 'inputs> {
    pub(super) runner: &'booting mut Runner<'inputs>,
    pub(super) opened: Option<OpenDatabase>,
}

struct Finalizing {
    prometheus_directory: Option<PathBuf>,
    shared: Shared,
    loaded: Loaded,
    agents: Arc<AgentRegistry>,
    redis: RedisSelection,
    ending: Ending,
    model_sync: ModelSyncParts,
    config_sync: ConfigSync,
    chat: ChatExecutor,
}

impl Booting<'_, '_> {
    // B8374's order, with load_config's steps before the database as in proxy_startup_event
    pub(super) async fn boot(&mut self, first: &First) -> Result<Startup, LifespanError> {
        let prometheus_directory = prometheus_directory(&self.runner.inputs.environment);
        self.runner.early(prometheus_directory.as_deref()).await?;
        let config_path = self.runner.configuration().await?;
        let resolved = shared::resolve(self.runner, config_path.as_deref()).await?;
        shared::settle_config(self.runner).await?;
        let directory = prometheus_directory.as_deref();
        let shared = shared::shared(self.runner, first, &resolved, directory)?;
        boot::run(self.runner, config_path.as_deref()).await?;
        let (loaded, read) = loading::load(
            self.runner,
            first,
            &shared,
            config_path.as_deref(),
            &resolved.chat.client,
        )
        .await?;
        let config = &self.runner.inputs.config;
        let non_llm = non_llm::load(config, config_path.as_deref(), &resolved).await?;
        let agents = &non_llm.agents;
        database::open(self.runner, first, &shared, agents, &mut self.opened).await?;
        let built = self.build_model_sync(&resolved, &loaded)?;
        let config_sync = sync::step(self, &shared, &loaded, read, &non_llm).await?;
        let (redis, ending) = self.serving(&shared, &loaded, agents).await?;
        self.finish(
            first,
            Finalizing {
                prometheus_directory,
                shared,
                loaded,
                agents: non_llm.agents,
                redis,
                ending,
                model_sync: built,
                config_sync,
                chat: resolved.chat,
            },
        )
    }

    fn finish(&mut self, first: &First, finalizing: Finalizing) -> Result<Startup, LifespanError> {
        let Finalizing {
            prometheus_directory,
            shared,
            loaded,
            agents,
            redis,
            ending,
            model_sync,
            config_sync,
            chat,
        } = finalizing;
        limiter::install(self.runner, first, &shared)?;
        let environment = &self.runner.inputs.environment;
        let opened = self.opened.take();
        let (database, stop) = stop_parts(first, opened, ending, prometheus_directory, environment);
        let reloads = PeriodicReloads::new(&CatalogProvenance::default(), Utc::now());
        let booted = Booted {
            model_sync: ModelSync {
                reload_sources: model_sync.reload.sources,
                cost_map: model_sync.reload.cost_map,
                beta_headers: model_sync.reload.beta_headers,
                config_params: model_sync.config_params,
                spend_leases: Arc::clone(&redis.leases),
            },
            loaded,
            redis,
            database,
            stop,
            reloads: Arc::new(reloads),
            agents,
            config_sync,
        };
        Ok(Startup {
            started: started(first, shared, booted),
            chat,
        })
    }

    fn build_model_sync(
        &self,
        resolved: &shared::Resolved,
        loaded: &Loaded,
    ) -> Result<ModelSyncParts, StepError> {
        model_sync::build(
            &self.runner.inputs.config,
            &self.runner.inputs.environment,
            &resolved.chat.client,
            &loaded.values,
            self.opened.as_ref().map(|open| &open.handle),
        )
    }

    async fn serving(
        &self,
        shared: &Shared,
        loaded: &Loaded,
        agents: &Arc<AgentRegistry>,
    ) -> Result<(RedisSelection, Ending), LifespanError> {
        let startup = self.runner.inputs.startup.as_ref();
        let config = &self.runner.inputs.config;
        let coordination = startup.coordination_settings(config)?;
        let database = self.opened.as_ref().map(|open| &open.handle);
        let selecting = Selecting {
            coordination: &coordination,
            database,
            shared,
            cache: &loaded.cache,
        };
        let redis = select_redis(self.runner, selecting).await?;
        transaction_buffer::check_transaction_buffer(&coordination, redis.buffer_presence())?;
        let mock = &config.sections.mock_testing_params;
        warnings::warn_mock_testing(mock, &GATED_MOCK_PARAM_NAMES);
        self.runner.semantic_filter().await?;
        let jwt_agents = Arc::clone(agents);
        let jwt_handler = startup
            .jwt_auth(&shared.auth_cache, config, jwt_agents)
            .await?;
        startup.prompt_injection(config).await?;
        let max_budget = startup.max_budget(config);
        if let Some(handle) = database.filter(|_| max_budget > Decimal::ZERO) {
            startup.proxy_budget(handle, config).await?;
            startup
                .warm_spend(handle, config, &shared.auth_cache)
                .await?;
        }
        warnings::warn_budget_without_db(max_budget, boot::database_presence(database.is_some()));
        let fail_closed = config.sections.rate_limiter_settings.fail_closed;
        warnings::warn_fail_closed_without_redis(fail_closed, redis.usage_presence());
        let (model_info, scheduler) = runtime(self.runner, database).await?;
        let ending = Ending {
            audit: Arc::clone(&loaded.audit),
            model_info,
            scheduler,
            tracing: self.runner.tracing().await?,
            jwt_handler,
        };
        Ok((redis, ending))
    }
}

async fn runtime(
    runner: &Runner<'_>,
    database: Option<&DatabaseHandle>,
) -> Result<(Option<ModelInfoRefresh>, Option<ProxyScheduler>), LifespanError> {
    let (startup, config) = (runner.inputs.startup.as_ref(), &runner.inputs.config);
    let mut scheduler = None;
    let general_settings = if let Some(handle) = database {
        let jobs = startup.background_jobs().await?;
        scheduler = jobs.map(|registered| registered.scheduler);
        startup.default_team_budgets(handle, config).await?;
        startup.ui_settings(handle, config).await?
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
            scheduler: scheduler.as_mut(),
            general_settings,
        })
        .await?;
    let model_info = match refresh {
        ModelInfoRefresh::Disabled => None,
        other @ (ModelInfoRefresh::Proxy | ModelInfoRefresh::Private(_)) => Some(other),
    };
    if let Some(handle) = database {
        startup.roi_scheduled_sync(handle, config).await?;
    }
    Ok((model_info, scheduler))
}
