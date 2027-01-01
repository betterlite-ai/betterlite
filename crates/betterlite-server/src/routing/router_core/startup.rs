use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_core::message_utilities::prompt_cache_checks::PromptCacheSettings;
use betterlite_router::io_token_limits::{Outcome, settle};
use betterlite_router::io_token_reservations::error::IoPreCallError;
use betterlite_router::io_token_reservations::estimate::TokenizerInputCounter;
use betterlite_router::io_token_reservations::limits::IoDeployment;
use betterlite_router::io_token_reservations::reservation::{
    IoReservation, clear_reservation, read_reservation, stash_reservation,
};
use betterlite_router::io_token_reservations::service::IoTokenReservations;
use betterlite_router::io_token_reservations::usage::ReconcileUsage;
use betterlite_router::model_rate_limits::service::IoTokenReservationHook;
use betterlite_router::prompt_affinity::service::{CountingGate, InjectionDefaults};
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::runtime::runtime_counter;
use betterlite_tokenizer::reservation::RequestBody;
use futures_util::FutureExt as _;
use thiserror::Error;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::RouterServices;
use super::rpm::windows::CacheWindows;
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::model_rate_limits::{ModelRateLimitInputs, ModelRateLimitStores};
use crate::routing::prompt_affinity::facts::{self, CatalogFactsError};
use crate::routing::prompt_affinity::{PromptAffinityError, PromptAffinityInputs};
use crate::state::ServerState;

pub(super) mod tests;

#[derive(Debug, Error)]
pub enum StartupServicesError {
    #[error(transparent)]
    Counter(#[from] CountError),
    #[error(transparent)]
    Facts(#[from] CatalogFactsError),
    #[error(transparent)]
    PromptAffinity(#[from] PromptAffinityError),
}

// Router.__init__ registers the optional pre-call checks the config names, over the router's own cache and routing Runtime
pub fn startup_services(
    state: &ServerState,
    config: &Config,
    runtime: Option<&RoutingRuntime>,
    cache: &Arc<DualCache<LocalMemoryOps>>,
) -> Result<RouterServices, StartupServicesError> {
    let client = Arc::new(state.shared.client.clone());
    let counter = Arc::new(runtime_counter(
        config,
        &client,
        &state.shared.model_cost.load().catalog,
    )?);
    let inputs = prompt_affinity_inputs(state, config, cache, Arc::clone(&counter))?;
    let started = RouterServices::from_config(config, inputs)?;
    let services = started
        .with_model_rate_limits(model_rate_limits_inputs(state, runtime, counter))
        .with_usage_windows(Arc::new(CacheWindows {
            cache: Arc::clone(cache),
        }))
        .with_credentials(Arc::clone(&state.shared.credentials));
    let Some(routing) = runtime else {
        return Ok(services);
    };
    Ok(services
        .with_cooldowns(
            Arc::clone(&routing.cooldowns),
            Arc::clone(&state.shared.router),
        )
        .with_rpm_counters(Arc::<RouterCounters<RoutingStateStore>>::clone(
            &routing.counters,
        ))
        .with_strategy_state(
            Arc::clone(&routing.strategies),
            state.routing.services().least_busy(),
        ))
}

fn prompt_affinity_inputs(
    state: &ServerState,
    config: &Config,
    cache: &Arc<DualCache<LocalMemoryOps>>,
    counter: Arc<Counter>,
) -> Result<PromptAffinityInputs<LocalMemoryOps>, StartupServicesError> {
    let settings = PromptCacheSettings {
        minimum_token_override: config.sections.gemini_cache_create.minimum_token_override,
    };
    let policy = facts::cache_policy(config, &state.shared.environment);
    let catalog = Arc::clone(&state.shared.model_cost.load().catalog);
    Ok(PromptAffinityInputs {
        cache: Arc::clone(cache),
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
            alias_map: config.sections.pre_call.model_alias_map.clone(),
        },
    })
}

// what ModelRateLimitingCheck is built from; a server without a routing runtime has no stores to count in
fn model_rate_limits_inputs(
    state: &ServerState,
    routing: Option<&RoutingRuntime>,
    counter: Arc<Counter>,
) -> Option<ModelRateLimitInputs> {
    let runtime = routing?;
    let pool = Arc::clone(&runtime.pool);
    let io = Arc::clone(&runtime.io);
    let reservations = IoTokenReservations {
        counter: io,
        estimator: Arc::new(TokenizerInputCounter { counter, pool }),
        model_cost: Arc::clone(&state.shared.model_cost),
        clock: Arc::new(SystemTime::now),
    };
    let stores = ModelRateLimitStores {
        local: Arc::clone(&runtime.local),
        remote: runtime.io.remote.clone(),
    };
    let hook: Arc<dyn IoTokenReservationHook> = Arc::new(RuntimeIoHook {
        reservations: Arc::new(reservations),
        tasks: runtime.refunds.clone(),
    });
    Some(ModelRateLimitInputs {
        stores,
        io: Some(hook),
        clock: Arc::new(SystemTime::now),
    })
}

// LiteLLM keeps each request's io reservation in that request's kwargs, so one check serves concurrent requests
struct RuntimeIoHook {
    reservations: Arc<IoTokenReservations>,
    tasks: TaskTracker,
}

impl RuntimeIoHook {
    fn settle_blocking(&self, request: &mut RequestBody, outcome: Outcome) {
        let Some(held) = read_reservation(request) else {
            return;
        };
        clear_reservation(request);
        if held.itpm_key.is_none() && held.otpm_key.is_none() {
            return;
        }
        let counter = Arc::clone(&self.reservations.counter);
        let mut body = RequestBody::new();
        stash_reservation(&mut body, &held);
        let mut settled = Box::pin(async move {
            settle(counter.as_ref(), &mut body, outcome).await;
        });
        // A local write settles now; an unfinished remote write rides the runtime's refund tracker.
        if settled.as_mut().now_or_never().is_none() {
            Handle::try_current().map_or_else(
                |error| tracing::warn!(%error, "no runtime to finish the token refund"),
                |runtime| {
                    self.tasks.spawn_on(settled, &runtime);
                },
            );
        }
    }

    async fn settle_async(&self, request: &mut RequestBody, outcome: Outcome) {
        settle(self.reservations.counter.as_ref(), request, outcome).await;
        clear_reservation(request);
    }
}

#[async_trait]
impl IoTokenReservationHook for RuntimeIoHook {
    async fn reserve(
        &self,
        deployment: &IoDeployment<'_>,
        request: &mut RequestBody,
    ) -> Result<Option<IoReservation>, IoPreCallError> {
        clear_reservation(request);
        self.reservations.pre_call_check(deployment, request).await
    }

    // io_token_reconcile_success settles the reservation the success event's metadata carries against the reported usage
    fn reconcile(&self, request: &mut RequestBody, usage: ReconcileUsage) {
        self.settle_blocking(request, Outcome::Success(usage));
    }

    async fn async_reconcile(&self, request: &mut RequestBody, usage: ReconcileUsage) {
        self.settle_async(request, Outcome::Success(usage)).await;
    }

    fn refund(&self, request: &mut RequestBody) {
        self.settle_blocking(request, Outcome::Failure);
    }

    async fn async_refund(&self, request: &mut RequestBody) {
        self.settle_async(request, Outcome::Failure).await;
    }
}
