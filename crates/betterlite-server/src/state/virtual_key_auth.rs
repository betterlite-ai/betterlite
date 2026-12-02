use std::sync::Arc;

use betterlite_auth::auth_errors::request_state::ReceivedClock;
use chrono::{DateTime, Utc};

use crate::state::shared::Shared;
use crate::virtual_key_auth::ports::{
    AuthScopes, Clock, CustomAuth, IdentitySeal, InternalAdmission, NoIdentitySeal, PostCustomAuth,
    PrincipalProjection, RequestPrincipal, SpendScopes, Telemetry,
};
use betterlite_config::types::Config;

pub struct SystemClock;

impl ReceivedClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

// Ports B054 and B110 install; the clock and the no-op collaborators keep a plain server running.
pub struct Slot {
    pub custom: Option<Arc<dyn CustomAuth>>,
    pub post: Option<Arc<dyn PostCustomAuth>>,
    pub telemetry: Option<Telemetry>,
    pub clock: Clock,
    pub principal: Arc<dyn PrincipalProjection>,
    pub identity_seal: Arc<dyn IdentitySeal>,
    pub scopes: Arc<dyn AuthScopes>,
    pub internal_admission: Option<Arc<dyn InternalAdmission>>,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            custom: None,
            post: None,
            telemetry: None,
            clock: Arc::new(SystemClock),
            principal: Arc::new(RequestPrincipal),
            identity_seal: Arc::new(NoIdentitySeal),
            scopes: Arc::new(SpendScopes::default()),
            internal_admission: None,
        }
    }
}
