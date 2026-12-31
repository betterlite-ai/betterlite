mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::judge_primitives::provider_qualified::ProviderCache;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_server_inference::judge_targets::resolution::JudgeResolution;
use betterlite_server_inference::shadow_calls::UniformCoin;
use betterlite_server_inference::shadow_eval_logger::traits::WallClock;
use betterlite_server_inference::shadow_evaluation::pipeline::FunnelRecorder;
use betterlite_server_inference::shadow_evaluation::runner::{
    AdvisoryBudgets, JudgeParts, PipelineEvaluation,
};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::runtime::runtime_counter;
use jiff::tz::TimeZoneDatabase;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};
use thiserror::Error;
use tokio_util::task::TaskTracker;

use crate::app::inference::shadow_eval::judges::judge_sdk;
use crate::app::inference::shadow_eval::{ShadowRouters, ShadowRoutersError, shadow_routers};
use crate::app::spend::budget::shadow_spend;
use crate::passthrough_runtime::cost::B068Costs;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::spend::runtime::SpendRuntimeSlot;
use crate::spend::startup::ShadowEvalStartup;
use crate::spend::startup::shadow::{ShadowSpendCounter, ShadowSpendReader, StoreShadowTables};
use crate::state::ServerState;
use crate::state::cost_service::{CostInputs, SlotError, build_cost_service};
use crate::state::shared::shared_stores;

#[derive(Debug, Error)]
pub enum ShadowWiringError {
    #[error("the shadow router could not be built: {0}")]
    Router(#[source] ShadowRoutersError),
    #[error("the judge SDK arm could not be built: {0}")]
    Judge(#[source] ShadowRoutersError),
    #[error("the central auth ports did not build, so the advisory budget gate has no readers")]
    Budgets,
    #[error("the shadow price map's cost service could not be built: {0}")]
    Prices(#[source] Box<SlotError>),
    #[error("the shadow price map's token counter could not be built: {0}")]
    Counter(#[source] Box<CountError>),
    #[error("the judge position coin could not be seeded: {0}")]
    Coin(#[source] SysError),
}

// _record_funnel_event over the spend runtime's queue, which the spend logs job drains after the spend logs
pub struct RuntimeFunnel {
    pub runtime: SpendRuntimeSlot,
}

impl FunnelRecorder for RuntimeFunnel {
    fn record(&self, job_id: &str, stage: FunnelStage) {
        // the lifespan fills the slot during start, so every stage reads it again
        let Some(runtime) = self.runtime.get() else {
            tracing::debug!(
                "shadow_eval: funnel increment failed for {job_id}: the spend runtime is not installed"
            );
            return;
        };
        runtime.usage.funnel.record(job_id, stage);
    }
}

// cost_tracking's ShadowEvalLogger(): its defaults read the proxy's router, database, spend counter and auth caches
pub(crate) fn shadow_eval_startup(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
) -> Result<Option<ShadowEvalStartup>, ShadowWiringError> {
    let Some(store) = &state.shared.db else {
        return Ok(None);
    };
    let router = Arc::new(shadow_routers(state).map_err(ShadowWiringError::Router)?);
    let funnel: Arc<dyn FunnelRecorder> = Arc::new(RuntimeFunnel {
        runtime: Arc::clone(&state.shared.spend_runtime),
    });
    let spend = shadow_spend(&state.shared);
    let evaluation = PipelineEvaluation {
        database: Some(StoreShadowTables {
            store: Arc::clone(store),
        }),
        counter: ShadowSpendCounter {
            write: Arc::clone(&spend.write_spend),
        },
        funnel: Arc::clone(&funnel),
        job_spend: Arc::new(ShadowSpendReader {
            read: spend.read_spend,
        }),
        budgets: advisory_budgets(state, tasks)?,
        judging: judge_parts(state, Arc::<ShadowRouters>::clone(&router))?,
        clock: Arc::new(WallClock),
    };
    Ok(Some(ShadowEvalStartup {
        router,
        funnel,
        evaluation: Arc::new(evaluation),
    }))
}

// _key_or_team_is_over_budget reads user_api_key_cache and proxy_logging_obj, the instances the auth checks hold
fn advisory_budgets(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
) -> Result<AdvisoryBudgets, ShadowWiringError> {
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(state, || shared_stores(&state.shared), tasks)
        .ok_or(ShadowWiringError::Budgets)?;
    Ok(AdvisoryBudgets {
        spend: Arc::clone(&ports.collaborators.spend),
        // TeamLookup's CachedTeams impl reads with check_cache_only=True, as the gate's get_team_object does
        teams: Arc::<TeamLookup>::clone(&ports.team_lookup),
        key_alerts: ports.member_checks.member_alerts.clone(),
        team_alerts: ports.member_checks.team_alerts.clone(),
        throttle_pct: state.config.sections.budget_primitives.throttle_pct,
    })
}

fn judge_parts(
    state: &Arc<ServerState>,
    provider: Arc<ShadowRouters>,
) -> Result<JudgeParts, ShadowWiringError> {
    let sdk = judge_sdk(state).map_err(ShadowWiringError::Judge)?;
    let random = StdRng::try_from_rng(&mut SysRng).map_err(ShadowWiringError::Coin)?;
    let shared = &state.shared;
    Ok(JudgeParts {
        provider,
        prices: Arc::new(shadow_prices(state)?),
        coin: Arc::new(UniformCoin::new(random)),
        sdk: Arc::new(sdk),
        cache: ProviderCache::default(),
        resolution: JudgeResolution {
            catalog: Arc::clone(&shared.model_cost.load().catalog),
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: shared.environment.clone(),
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::from(&state.config),
        },
    })
}

// a second cost service and tokenizer from their one recipe each: the server slot and ChatCalls keep theirs by value
fn shadow_prices(state: &ServerState) -> Result<B068Costs, ShadowWiringError> {
    let shared = &state.shared;
    let inputs = CostInputs {
        environment: &shared.environment,
        model_cost: &shared.model_cost,
        http: &shared.http,
        overrides: &shared.config_sync.runtime_overrides,
    };
    let service = build_cost_service(&state.config, inputs, TimeZoneDatabase::from_env())
        .map_err(|error| ShadowWiringError::Prices(Box::new(error)))?;
    let counter = runtime_counter(
        &state.config,
        &Arc::new(shared.http.clone()),
        &state.executor.model_cost.load().catalog,
    )
    .map_err(|error| ShadowWiringError::Counter(Box::new(error)))?;
    Ok(B068Costs {
        service: Arc::new(service),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::new(counter),
        }),
    })
}
