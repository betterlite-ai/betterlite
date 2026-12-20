use std::sync::Arc;
use std::time::SystemTime;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_router::io_token_limits::Attempt;
use betterlite_router::io_token_reservations::estimate::TokenizerInputCounter;
use betterlite_router::io_token_reservations::service::IoTokenReservations;
use betterlite_router::model_rate_limits::service::ModelRateLimits;
use betterlite_router::prompt_affinity::service::{CountingGate, InjectionDefaults};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::runtime::runtime_counter;
use thiserror::Error;

use super::RouterServices;
use crate::routing::model_rate_limits::{self, ModelRateLimitStores};
use crate::routing::prompt_affinity::facts::{self, CatalogFactsError};
use crate::routing::prompt_affinity::{PromptAffinityError, PromptAffinityInputs};
use crate::state::ServerState;

mod tests;

#[derive(Debug, Error)]
pub enum StartupServicesError {
    #[error(transparent)]
    Counter(#[from] CountError),
    #[error(transparent)]
    Facts(#[from] CatalogFactsError),
    #[error(transparent)]
    PromptAffinity(#[from] PromptAffinityError),
}

// Router.__init__ registers the optional pre-call checks the config names, over the server's shared cache and routing Runtime
pub fn startup_services(state: &ServerState) -> Result<RouterServices, StartupServicesError> {
    let client = Arc::new(state.shared.client.clone());
    let counter = Arc::new(runtime_counter(
        &state.config,
        &client,
        &state.shared.bundled_catalog,
    )?);
    let inputs = prompt_affinity_inputs(state, Arc::clone(&counter))?;
    let services = RouterServices::from_config(&state.config, inputs)?;
    Ok(services.with_model_rate_limits(model_rate_limits_check(state, counter)))
}

fn prompt_affinity_inputs(
    state: &ServerState,
    counter: Arc<Counter>,
) -> Result<PromptAffinityInputs<LocalMemoryOps>, StartupServicesError> {
    let settings = PromptCacheSettings {
        minimum_token_override: state
            .config
            .sections
            .gemini_cache_create
            .minimum_token_override,
    };
    let policy = facts::cache_policy(&state.config, &state.shared.environment);
    let catalog = Arc::clone(&state.shared.bundled_catalog);
    Ok(PromptAffinityInputs {
        cache: Arc::clone(&state.shared.cache),
        gate: Arc::new(CountingGate {
            counter,
            settings,
            catalog: Arc::clone(&catalog),
        }),
        facts: Arc::new(facts::bundled_facts()?),
        catalog,
        settings,
        defaults: InjectionDefaults {
            global_enabled: policy.global_enabled,
            ttl: policy.ttl.map(String::from),
            alias_map: state.config.sections.pre_call.model_alias_map.clone(),
        },
    })
}

fn model_rate_limits_check(state: &ServerState, counter: Arc<Counter>) -> Option<ModelRateLimits> {
    let runtime = state.token_limits.as_ref()?;
    let reservations = IoTokenReservations {
        counter: Arc::clone(&runtime.io),
        estimator: Arc::new(TokenizerInputCounter {
            counter,
            pool: Arc::clone(&runtime.pool),
        }),
        catalog: Arc::clone(&state.shared.bundled_catalog),
        clock: Arc::new(SystemTime::now),
    };
    let stores = ModelRateLimitStores {
        local: Arc::clone(&runtime.local),
        remote: runtime.io.remote.clone(),
    };
    // Attempt::bind is the only constructor of the io hook token_attempt uses; the closure returns no Attempt so the check keeps the hook
    let mut check: Option<ModelRateLimits> = None;
    let _attempt = Attempt::bind(Arc::new(reservations), runtime.refunds.clone(), |hook| {
        check = model_rate_limits::build(
            &state.config.sections.model_rate_limits,
            stores,
            Some(hook),
            Arc::new(SystemTime::now),
        );
        None
    });
    check
}
