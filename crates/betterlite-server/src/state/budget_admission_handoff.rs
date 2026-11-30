use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::budget_admission_handoff::Settings;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::reservation_request::ReservationServices;
use betterlite_auth::reservation_request::lease::LeaseRenewal;
use betterlite_auth::reservation_request::ports::{
    ReservationAdmission, ReservationCostSource, ReservationCounterSource, ReservationLeases,
    ReservationSettlement,
};
use betterlite_config::sections::budget_admission_handoff::flags;
use betterlite_config::types::Config;
use tokio_util::task::TaskTracker;

use crate::state::shared::Shared;

// the budget planner's collaborators; no production values exist until Shared carries them (B8610)
pub struct ReservationParts {
    pub counters: Arc<dyn ReservationCounterSource>,
    pub costs: Arc<dyn ReservationCostSource>,
    pub admission: Arc<dyn ReservationAdmission>,
    pub settlement: Arc<dyn ReservationSettlement>,
    pub leases: Option<Arc<dyn ReservationLeases>>,
    pub tasks: Option<Arc<TaskTracker>>,
    pub redis_default_ttl: i64,
    pub request_timeout: Duration,
    pub budget_exceeded_status: u16,
    pub throttle_percentage: Option<f64>,
}

impl ReservationParts {
    // the per-request view reserve_budget_for_request takes, the lease renewal included only when both halves exist
    #[must_use]
    pub fn services(&self) -> ReservationServices<'_> {
        let renewal = match (&self.leases, &self.tasks) {
            (Some(leases), Some(tasks)) => Some(LeaseRenewal {
                leases: Arc::clone(leases),
                redis_default_ttl: self.redis_default_ttl,
                request_timeout: self.request_timeout,
                tasks,
            }),
            _ => None,
        };
        ReservationServices {
            counters: self.counters.as_ref(),
            costs: self.costs.as_ref(),
            admission: self.admission.as_ref(),
            settlement: self.settlement.as_ref(),
            renewal,
            budget_exceeded_status: self.budget_exceeded_status,
            throttle_percentage: self.throttle_percentage,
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
    pub const fn new(config: &Config, _shared: &Shared) -> Self {
        let config_flags = flags(config);
        Self {
            settings: Settings {
                disable_budget_reservation: config_flags.disable_budget_reservation,
                apply_user_budget_to_team_keys: config_flags.apply_user_budget_to_team_keys,
                fail_closed_budget_enforcement: config_flags.fail_closed_budget_enforcement,
            },
            default_budget: None,
            reservation: None,
        }
    }
}
