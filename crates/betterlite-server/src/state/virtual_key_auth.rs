use crate::app::callbacks::telemetry::auth::{AuthPhases, IdentityBaggage};
use crate::state::central_auth_checks::PortsInstall;
use crate::state::shared::Shared;
use crate::virtual_key_auth::internal_job::ProductionAdmission;
use crate::virtual_key_auth::ports::{
    AuthScopes, Clock, CustomAuth, IdentitySeal, InternalAdmission, PostCustomAuth,
    PrincipalProjection, RequestPrincipal, SpendScopes, Telemetry,
};
use betterlite_auth::auth_errors::request_state::ReceivedClock;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_config::types::Config;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use chrono::{DateTime, Utc};
use std::sync::{Arc, Mutex};

pub struct SystemClock;
impl ReceivedClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
pub struct Slot {
    pub(crate) custom: Option<Arc<dyn CustomAuth>>,
    pub(crate) post: Option<Arc<dyn PostCustomAuth>>,
    pub(crate) telemetry: Option<Telemetry>,
    pub(crate) clock: Clock,
    pub(crate) principal: Arc<dyn PrincipalProjection>,
    pub(crate) identity_seal: Arc<dyn IdentitySeal>,
    pub(crate) scopes: Arc<dyn AuthScopes>,
    pub(crate) internal_admission: Option<Arc<dyn InternalAdmission>>,
    pub(crate) counters: Arc<SpendCounterScope>,
    pub(crate) central_ports: PortsInstall,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, shared: &Shared, runtime: Option<&Arc<LoggerRuntime>>) -> Self {
        let counters = Arc::new(SpendCounterScope::default());
        // one alerts slot for the central checks, the key read hook and the database health reporter
        let mut central_ports = PortsInstall::default();
        central_ports.alerts = Arc::clone(&shared.failure_alerts.alerts);
        central_ports.router = Arc::new(Mutex::new(Some(Arc::clone(&shared.router_views))));
        central_ports.budget = Arc::new(Mutex::new(Some(Arc::clone(&shared.budget))));
        Self {
            custom: None,
            post: None,
            telemetry: None,
            clock: Arc::new(SystemClock),
            principal: Arc::new(RequestPrincipal),
            identity_seal: Arc::new(IdentityBaggage {
                runtime: runtime.cloned(),
            }),
            scopes: Arc::new(AuthPhases {
                spend: SpendScopes {
                    scope: Arc::clone(&counters),
                },
                runtime: runtime.cloned(),
            }),
            internal_admission: Some(Arc::new(ProductionAdmission)),
            counters,
            central_ports,
        }
    }
}
