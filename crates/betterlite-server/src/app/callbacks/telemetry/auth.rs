use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::logger_runtime::hooks::seed_request_identity;
use betterlite_logging::otel::model::metadata::wire::payload::Auth;
use betterlite_logging::otel::v2_callback::identity::IdentitySeed;
use betterlite_logging::otel::v2_callback::phase::PhaseSpan;
use betterlite_logging::otel::v2_callback::span_error::span_error_from_exception;
use opentelemetry::Context;
use opentelemetry::trace::TraceContextExt as _;

use crate::request_error_span::exception_facts;
use crate::virtual_key_auth::ports::{AuthScope, AuthScopes, IdentitySeal, SpendScopes};

// user_api_key_auth's `with phase_span(f"auth {route}"), spend_counter_batch_scope(...)` over the catalog's one runtime
pub(crate) struct AuthPhases {
    pub(crate) spend: SpendScopes,
    pub(crate) runtime: Option<Arc<LoggerRuntime>>,
}

// the with-statement leaves the spend scope first and ends the auth span last, the fields' drop order
struct PhaseScope<'scope> {
    spend: Box<dyn AuthScope + 'scope>,
    phase: Option<PhaseSpan>,
    runtime: Option<&'scope LoggerRuntime>,
}

impl AuthScopes for AuthPhases {
    fn enter(&self, route: &str) -> Box<dyn AuthScope + '_> {
        let runtime = self.runtime.as_deref();
        // runtime.py's phase_span: without the registered V2 logger the phase opens no span
        let phase = runtime.and_then(|active| {
            let hooks = active.hooks.as_ref()?;
            hooks.phase_span(&format!("auth {route}"), &active.trace.trace_context())
        });
        let spend = self.spend.enter(route);
        Box::new(PhaseScope {
            spend,
            phase,
            runtime,
        })
    }
}

impl AuthScope for PhaseScope<'_> {
    // use_span makes the phase the current span, so the key, user and team lookups parent on it
    fn context(&self) -> Context {
        let outer = self.spend.context();
        let Some(phase) = self.phase.as_ref() else {
            return outer;
        };
        outer.with_remote_span_context(phase.span.context.clone())
    }

    // start_phase_span stamps the exception that leaves the phase; a rendered stage answer keeps only its status
    fn fail(&self, raised: Option<&ProxyException>, status: StatusCode) {
        self.spend.fail(raised, status);
        let Some(phase) = self.phase.as_ref() else {
            return;
        };
        let Some(callback) = self
            .runtime
            .and_then(|active| active.registered.registered_v2_logger())
        else {
            return;
        };
        let facts = raised.map(|exception| exception_facts("ProxyException", exception));
        let code = raised.is_none().then_some(status.as_u16());
        phase.record_error(&span_error_from_exception(
            &callback.error_info,
            facts.as_ref(),
            code,
            None,
        ));
    }
}

// seed_request_identity once the auth phase closed, so the baggage outlives the phase's context
pub(crate) struct IdentityBaggage {
    pub(crate) runtime: Option<Arc<LoggerRuntime>>,
}

impl IdentitySeal for IdentityBaggage {
    fn seal(&self, auth: &UserAPIKeyAuth, model: Option<&str>) -> Option<Context> {
        let runtime = self.runtime.as_deref()?;
        // the projection reads the key's serde form, as the tenant destination adapter does
        let identity: Auth = match serde_json::to_value(auth).and_then(serde_json::from_value) {
            Ok(projected) => projected,
            Err(error) => {
                // LiteLLM's seed_request_identity swallows every failure and the request goes on unlabeled
                tracing::debug!(%error, "the request identity could not be read for its baggage");
                return None;
            }
        };
        let seed = IdentitySeed {
            auth: &identity,
            model,
            request_metadata: None,
            ambient_span: None,
        };
        let mut trace = runtime.trace.trace_context();
        seed_request_identity(runtime, &seed, &mut trace)
    }
}
