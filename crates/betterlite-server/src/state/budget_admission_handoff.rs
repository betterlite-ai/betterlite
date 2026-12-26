pub(crate) mod counters;
pub(crate) mod estimates;
mod tests;

use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_key_budgets::key_budget::BUDGET_EXCEEDED_STATUS;
use betterlite_auth::auth_request_models::catalog::{ManagedIdDecoders, ModelCatalog};
use betterlite_auth::budget_admission_handoff::Settings;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::reservation_request::ReservationServices;
use betterlite_auth::reservation_request::lease::LeaseRenewal;
use betterlite_auth::reservation_request::ports::ReservationCounterSource;
use betterlite_config::sections::budget_admission_handoff::flags;
use betterlite_config::types::Config;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::reservation::schedule::BoundedPool;
use tokio_util::task::TaskTracker;

use self::estimates::{RequestEstimates, TokenCounts};
use crate::budget_services::reservation_ports::{RequestCounters, ReservationBackend};
use crate::router_views::RouterViews;
use crate::state::shared::Shared;

// the offloaded token counts that may run at once, the bound routing/io_token_limits.rs gives its pool
const TOKEN_COUNT_WORKERS: usize = 4;

// what the reservation keeps for the process; the router, the Redis tier and the estimate are read per request
pub struct ReservationParts {
    pub backend: Arc<dyn ReservationBackend>,
    pub router_views: Arc<RouterViews>,
    pub pool: BoundedPool,
    pub tasks: TaskTracker,
    pub request_timeout: Duration,
    pub budget_exceeded_status: u16,
    pub throttle_percentage: Option<f64>,
}

// the request's own collaborators the reservation reads beside the parts
#[derive(Clone, Copy)]
pub(crate) struct RequestInputs<'request> {
    pub(crate) counters: &'request dyn ReservationCounterSource,
    pub(crate) counter: Option<&'request Arc<Counter>>,
    pub(crate) lookup: Option<&'request CatalogLookup>,
    pub(crate) catalog: Option<&'request dyn ModelCatalog>,
    pub(crate) decoders: &'request dyn ManagedIdDecoders,
}

// one request's reservation: the router view and the counter backend with its Redis tier, each read once when it is built
pub(crate) struct RequestReservation<'request> {
    parts: &'request ReservationParts,
    counters: &'request dyn ReservationCounterSource,
    backend: Box<dyn RequestCounters>,
    estimates: RequestEstimates<'request>,
}

impl ReservationParts {
    // a router B8381 or a config reload installs later reaches the next request, since the view is read here
    #[must_use]
    pub(crate) fn request<'request>(
        &'request self,
        inputs: RequestInputs<'request>,
    ) -> RequestReservation<'request> {
        RequestReservation {
            parts: self,
            counters: inputs.counters,
            backend: self.backend.open(),
            estimates: RequestEstimates {
                router: self.router_views.current(),
                tokens: TokenCounts {
                    counter: inputs.counter,
                    pool: &self.pool,
                },
                lookup: inputs.lookup,
                catalog: inputs.catalog,
                decoders: inputs.decoders,
            },
        }
    }
}

impl RequestReservation<'_> {
    // the view reserve_budget_for_request takes, its lease renewal present only while this request's spend cache has Redis
    #[must_use]
    pub(crate) fn services(&self) -> ReservationServices<'_> {
        let counters: &dyn RequestCounters = self.backend.as_ref();
        let renewal = self
            .backend
            .redis_default_ttl()
            .map(|redis_default_ttl| LeaseRenewal {
                leases: Arc::<dyn ReservationBackend>::clone(&self.parts.backend),
                redis_default_ttl,
                request_timeout: self.parts.request_timeout,
                tasks: &self.parts.tasks,
            });
        ReservationServices {
            counters: self.counters,
            costs: &self.estimates,
            admission: counters,
            settlement: counters,
            renewal,
            budget_exceeded_status: self.parts.budget_exceeded_status,
            throttle_percentage: self.parts.throttle_percentage,
        }
    }
}

pub struct Slot {
    pub settings: Settings,
    pub default_budget: Option<Arc<dyn KeyDefaultBudgetSource>>,
    pub reservation: Option<Arc<ReservationParts>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let config_flags = flags(config);
        let reservation = if config_flags.disable_budget_reservation.0 {
            None
        } else {
            reservation_parts(config, shared)
        };
        Self {
            settings: Settings {
                disable_budget_reservation: config_flags.disable_budget_reservation,
                apply_user_budget_to_team_keys: config_flags.apply_user_budget_to_team_keys,
                fail_closed_budget_enforcement: config_flags.fail_closed_budget_enforcement,
            },
            default_budget: None,
            reservation,
        }
    }
}

// the process-wide parts, none while no settlement backend can charge a counter
fn reservation_parts(config: &Config, shared: &Shared) -> Option<Arc<ReservationParts>> {
    let backend = shared.budget.reservations()?;
    // litellm.request_timeout; a negative or unplaceable timeout leaves a deadline already past, ending the renewal at once
    let request_timeout =
        Duration::try_from_secs_f64(config.sections.routing_timeouts.global.seconds)
            .unwrap_or(Duration::ZERO);
    Some(Arc::new(ReservationParts {
        backend,
        router_views: Arc::clone(&shared.router_views),
        pool: BoundedPool::new(TOKEN_COUNT_WORKERS),
        tasks: TaskTracker::new(),
        request_timeout,
        budget_exceeded_status: BUDGET_EXCEEDED_STATUS,
        throttle_percentage: config.sections.budget_primitives.throttle_pct,
    }))
}
