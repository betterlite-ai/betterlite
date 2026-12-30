use std::sync::Arc;

use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::passthrough_stream_lifecycle::failure::StreamFailureDispatch;
use betterlite_logging::passthrough_stream_lifecycle::lifecycle::StreamLifecycle;
use betterlite_logging::passthrough_stream_logging::router::StreamLoggingRouter;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_redact::secret::Redactor;

use super::DepsError;
use super::failure::StreamFailures;
use super::logging::PassThroughLogs;
use super::pool::SharedClientPool;
use crate::app::pass_through::ports::logging::HooksAdapter;
use crate::app::pass_through::sockets::upstream::TungsteniteConnector;
use crate::pass_through_lifecycle::handler::keepalive::CommentPingKeepalive;
use crate::pass_through_lifecycle::handler::ports::MergedCustomHeaders;
use crate::pass_through_lifecycle::handler::{HandlerDeps, HandlerSettings, PassThroughHandler};
use crate::pass_through_lifecycle::request_prep::logging::LoggingObjectFactory;
use crate::pass_through_lifecycle::request_prep::prepare::{PassThroughDeps, RequestPrep};
use crate::pass_through_lifecycle::request_prep::send::UpstreamSender;
use crate::pass_through_lifecycle::request_prep::types::ProxyHooks;
use crate::pass_through_lifecycle::websocket::{WebSocketDeps, WebSocketRelay};
use crate::passthrough_runtime::PassThroughRuntime;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// What every request's handler and relay share: B8641's hooks, the logging objects, one redactor and the stream failure ports.
pub struct Collaborators {
    pub hooks: Arc<dyn ProxyHooks>,
    pub logs: Arc<dyn LoggingObjectFactory>,
    pub redactor: Arc<Redactor>,
    pub failures: Arc<dyn StreamFailureDispatch>,
    pub clock: Arc<dyn SuccessClock>,
    pub cost_injection_enabled: bool,
}

impl Collaborators {
    // one failure runtime and clock for the process; each request's lifecycle adds its own binder
    pub fn new(state: &Arc<ServerState>) -> Result<Self, DepsError> {
        let wiring = Slot::wiring(state).map_err(|error| DepsError::Logging(Box::new(error)))?;
        let failures =
            failure_runtime(state).map_err(|error| DepsError::Failure(Box::new(error)))?;
        let redactor = Arc::clone(&failures.redactor);
        let logs = PassThroughLogs {
            success: Arc::clone(&wiring.success),
            redactor: Arc::clone(&redactor),
        };
        Ok(Self {
            hooks: Arc::new(HooksAdapter {
                logging: Arc::clone(&state.shared.proxy_logging),
            }),
            logs: Arc::new(logs),
            redactor,
            failures: Arc::new(StreamFailures {
                runtime: Arc::new(failures),
            }),
            clock: Arc::clone(&wiring.success.clock),
            cost_injection_enabled: state.config.sections.stream_usage_cost.enabled,
        })
    }

    // B3609's stream ports over the one runtime's queue, with the binder of the request the stream belongs to
    #[must_use]
    pub fn streaming(
        &self,
        runtime: &PassThroughRuntime,
        binder: &Arc<dyn ReservationBinder>,
    ) -> StreamLifecycle {
        let handles = &runtime.streaming;
        StreamLifecycle {
            tasks: runtime.tasks.clone(),
            router: Arc::clone(&handles.router),
            passthrough: Arc::clone(&runtime.passthrough),
            route: Arc::<StreamLoggingRouter>::clone(&handles.router),
            cost_injection: Arc::clone(&handles.cost_injection),
            anthropic_partial_usage: Arc::clone(&handles.partial_usage),
            failure_dispatch: Arc::clone(&self.failures),
            queue: Arc::clone(&handles.queue),
            binder: Arc::clone(binder),
            deferred: None,
            clock: Arc::clone(&self.clock),
            cost_injection_enabled: self.cost_injection_enabled,
        }
    }
}

// B3613's handler over the runtime's completion, queue and stream handles; the binder marks one request's reservation.
#[must_use]
pub fn handler(
    state: &ServerState,
    runtime: &PassThroughRuntime,
    parts: &Collaborators,
    binder: Arc<dyn ReservationBinder>,
) -> PassThroughHandler {
    let sections = &state.config.sections;
    let client = state.shared.http.clone();
    let Collaborators {
        hooks,
        logs,
        redactor,
        ..
    } = parts;
    let prep = RequestPrep::new(PassThroughDeps {
        hooks: Arc::clone(hooks),
        client_pool: Arc::new(SharedClientPool {
            client: client.clone(),
        }),
        config: sections.passthrough_request_policies,
        logs: Arc::clone(logs),
        redactor: Arc::clone(redactor),
    });
    let settings = HandlerSettings {
        keepalive: sections.assistant_keepalive.clone(),
        error_body_call_id: sections.error_body_call_id.clone(),
        logging_privacy: sections.logging_privacy,
    };
    let deps = HandlerDeps {
        prep,
        sender: UpstreamSender { client },
        hooks: Arc::clone(hooks),
        headers: Arc::new(MergedCustomHeaders {
            timing: sections.detailed_timing,
        }),
        keepalive: Arc::new(CommentPingKeepalive),
        completion: Arc::clone(&runtime.completion),
        worker: Arc::clone(&runtime.streaming.queue),
        streaming: Arc::new(parts.streaming(runtime, &binder)),
        binder,
        settings,
    };
    PassThroughHandler { deps }
}

// B3612's relay over the HTTP handler's own hooks, stream queue, completion and binder, so both log alike.
#[must_use]
pub fn websocket(
    state: &ServerState,
    handler: &PassThroughHandler,
    parts: &Collaborators,
) -> WebSocketRelay {
    let HandlerDeps {
        hooks,
        worker,
        completion,
        binder,
        ..
    } = &handler.deps;
    WebSocketRelay::new(WebSocketDeps {
        hooks: Arc::clone(hooks),
        logs: Arc::clone(&parts.logs),
        worker: Arc::clone(worker),
        completion: Arc::clone(completion),
        binder: Arc::clone(binder),
        connector: Arc::new(TungsteniteConnector {
            proxy: Arc::clone(&state.shared.http.policy),
        }),
        redactor: Arc::clone(&parts.redactor),
    })
}
