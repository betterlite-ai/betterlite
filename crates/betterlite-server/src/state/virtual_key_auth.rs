use crate::state::central_auth_checks::PortsInstall;
use crate::state::shared::Shared;
use crate::virtual_key_auth::ports::{
    AuthScopes, Clock, CustomAuth, IdentitySeal, InternalAdmission, NoIdentitySeal, PostCustomAuth,
    PrincipalProjection, RequestPrincipal, SpendScopes, Telemetry,
};
use betterlite_auth::auth_errors::request_state::ReceivedClock;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_config::types::Config;
use chrono::{DateTime, Utc};
use std::sync::Arc;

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
    // the one admission counter scope the auth scope and the centralized checks share
    pub(crate) counters: Arc<SpendCounterScope>,
    // the central checks' lazy build state, which the central Slot cannot hold: B8621's MCP fixture builds it from settings alone
    pub(crate) central_ports: PortsInstall,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, _shared: &Shared) -> Self {
        let counters = Arc::new(SpendCounterScope::default());
        Self {
            custom: None,
            post: None,
            telemetry: None,
            clock: Arc::new(SystemClock),
            principal: Arc::new(RequestPrincipal),
            identity_seal: Arc::new(NoIdentitySeal),
            scopes: Arc::new(SpendScopes {
                scope: Arc::clone(&counters),
            }),
            internal_admission: Some(Arc::new(
                crate::virtual_key_auth::internal_job::ProductionAdmission,
            )),
            counters,
            central_ports: PortsInstall::default(),
        }
    }
}
