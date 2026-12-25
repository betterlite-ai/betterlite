use std::sync::Arc;

use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::passthrough_stream_lifecycle::failure::StreamFailureDispatch;
use betterlite_logging::passthrough_stream_lifecycle::lifecycle::StreamLifecycle;
use betterlite_logging::passthrough_stream_logging::router::StreamLoggingRouter;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_redact::secret::Redactor;

use super::error::PassThroughStateError;
use super::failure::RuntimeFailureDispatch;
use super::logging::PassThroughLogs;
use super::pool::SharedClientPool;
use crate::pass_through_lifecycle::handler::keepalive::CommentPingKeepalive;
use crate::pass_through_lifecycle::handler::ports::MergedCustomHeaders;
use crate::pass_through_lifecycle::handler::{HandlerDeps, HandlerSettings, PassThroughHandler};
use crate::pass_through_lifecycle::request_prep::prepare::{PassThroughDeps, RequestPrep};
use crate::pass_through_lifecycle::request_prep::send::UpstreamSender;
use crate::pass_through_lifecycle::request_prep::types::ProxyHooks;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::state::ServerState;

// The shared values B3613's handler closes over, read once by the first mount
pub struct HandlerParts<'parts> {
    pub runtime: &'parts PassThroughRuntime,
    pub wiring: &'parts LoggingWiring,
    pub hooks: Arc<dyn ProxyHooks>,
    pub failures: Arc<dyn StreamFailureDispatch>,
    pub redactor: Arc<Redactor>,
}

// B3613's one handler per process: the first mount stores it in Shared.pass_through_handler and every later mount reads that one
pub fn shared_handler(
    state: &ServerState,
    runtime: &PassThroughRuntime,
    wiring: &LoggingWiring,
    hooks: Arc<dyn ProxyHooks>,
) -> Result<Arc<PassThroughHandler>, PassThroughStateError> {
    let slot = &state.shared.pass_through_handler;
    if let Some(handler) = slot.get() {
        return Ok(Arc::clone(handler));
    }
    let failures = Arc::new(
        failure_runtime(state).map_err(|source| PassThroughStateError::Failure { source })?,
    );
    let parts = HandlerParts {
        runtime,
        wiring,
        hooks,
        failures: Arc::new(RuntimeFailureDispatch {
            runtime: Arc::clone(&failures),
        }),
        redactor: Arc::clone(&failures.redactor),
    };
    let handler = Arc::new(pass_through_handler(state, parts));
    Ok(Arc::clone(slot.get_or_init(|| handler)))
}

// pass_through_request's collaborators over the server's one client, the proxy hooks and the shared runtime
#[must_use]
pub fn pass_through_handler(state: &ServerState, parts: HandlerParts<'_>) -> PassThroughHandler {
    let binder = parts.runtime.binder(None);
    let streaming = Arc::new(lifecycle(state, &parts, Arc::clone(&binder)));
    let prep = request_prep(state, &parts);
    let sections = &state.config.sections;
    PassThroughHandler {
        deps: HandlerDeps {
            prep,
            sender: UpstreamSender {
                client: state.shared.http.clone(),
            },
            hooks: parts.hooks,
            headers: Arc::new(MergedCustomHeaders {
                timing: sections.detailed_timing,
            }),
            keepalive: Arc::new(CommentPingKeepalive),
            completion: Arc::clone(&parts.runtime.completion),
            worker: Arc::clone(&parts.runtime.streaming.queue),
            binder,
            streaming,
            settings: HandlerSettings {
                keepalive: sections.assistant_keepalive.clone(),
                error_body_call_id: sections.error_body_call_id.clone(),
                logging_privacy: sections.logging_privacy,
            },
        },
    }
}

// the request half: the per-timeout client pool is the one server client, and each call's Logging object reaches the one success handler
fn request_prep(state: &ServerState, parts: &HandlerParts<'_>) -> RequestPrep {
    RequestPrep::new(PassThroughDeps {
        hooks: Arc::clone(&parts.hooks),
        client_pool: Arc::new(SharedClientPool {
            client: state.shared.http.clone(),
        }),
        config: state.config.sections.passthrough_request_policies,
        logs: Arc::new(PassThroughLogs {
            success: Arc::clone(&parts.wiring.success),
            redactor: Arc::clone(&parts.redactor),
        }),
    })
}

// B3609's stream lifecycle over the runtime's stream handles; no deferred parking, since only post-call guardrails arm it per request
fn lifecycle(
    state: &ServerState,
    parts: &HandlerParts<'_>,
    binder: Arc<dyn ReservationBinder>,
) -> StreamLifecycle {
    let streaming = &parts.runtime.streaming;
    StreamLifecycle {
        tasks: parts.runtime.tasks.clone(),
        router: Arc::clone(&streaming.router),
        passthrough: Arc::clone(&parts.runtime.passthrough),
        route: Arc::<StreamLoggingRouter>::clone(&streaming.router),
        cost_injection: Arc::clone(&streaming.cost_injection),
        anthropic_partial_usage: Arc::clone(&streaming.partial_usage),
        failure_dispatch: Arc::clone(&parts.failures),
        queue: Arc::clone(&streaming.queue),
        binder,
        deferred: None,
        clock: Arc::clone(&parts.wiring.success.clock),
        cost_injection_enabled: state.config.sections.stream_usage_cost.enabled,
    }
}
