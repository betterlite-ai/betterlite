use std::sync::Arc;

use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::v2_callback::phase::PhaseSpan;

use crate::virtual_key_auth::ports::{AuthScopes, SpendScopes};

// user_api_key_auth's `with phase_span(f"auth {route}"), spend_counter_batch_scope(...)` over the catalog's one runtime
pub(crate) struct AuthPhases {
    pub(crate) spend: SpendScopes,
    pub(crate) runtime: Option<Arc<LoggerRuntime>>,
}

impl AuthPhases {
    // runtime.py's phase_span: without the registered V2 logger the phase opens no span
    pub(crate) fn phase(&self, route: &str) -> Option<PhaseSpan> {
        let runtime = self.runtime.as_deref()?;
        let hooks = runtime.hooks.as_ref()?;
        hooks.phase_span(&format!("auth {route}"), &runtime.trace.trace_context())
    }
}

// the with-statement leaves the spend scope first and ends the auth span last, the tuple's drop order
impl AuthScopes for AuthPhases {
    fn enter(&self, route: &str) -> Box<dyn Send + '_> {
        let phase = self.phase(route);
        let spend = self.spend.enter(route);
        Box::new((spend, phase))
    }
}
