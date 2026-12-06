use crate::state::shared::Shared;
use crate::virtual_key_auth::ports::{
    AuthScopes, Clock, CustomAuth, IdentitySeal, InternalAdmission, NoIdentitySeal, PostCustomAuth,
    PrincipalProjection, RequestPrincipal, SpendScopes, Telemetry,
};
use betterlite_auth::auth_errors::request_state::ReceivedClock;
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
