use std::sync::Arc;

use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::passthrough_stream_lifecycle::lifecycle::StreamLifecycle;
use betterlite_logging::passthrough_stream_logging::router::StreamLoggingRouter;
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

// What the HTTP handler and the WebSocket relay share: B8641's hooks, the logging objects and one redactor.
pub struct Collaborators {
    pub hooks: Arc<dyn ProxyHooks>,
    pub logs: Arc<dyn LoggingObjectFactory>,
    pub redactor: Arc<Redactor>,
    pub failures: Arc<StreamFailures>,
    pub clock: Arc<dyn SuccessClock>,
}

impl Collaborators {
    pub fn new(state: &Arc<ServerState>) -> Result<Self, DepsError> {
        let wiring = Slot::wiring(state).map_err(|error| DepsError::Logging(Box::new(error)))?;
        let failures =
            failure_runtime(state).map_err(|error| DepsError::Failure(Box::new(error)))?;
        let redactor = Arc::clone(&failures.redactor);
        Ok(Self {
            hooks: Arc::new(HooksAdapter {
                logging: Arc::clone(&state.shared.proxy_logging),
            }),
            logs: Arc::new(PassThroughLogs {
                success: Arc::clone(&wiring.success),
                redactor: Arc::clone(&redactor),
            }),
            redactor,
            failures: Arc::new(StreamFailures {
                runtime: Arc::new(failures),
            }),
            clock: Arc::clone(&wiring.success.clock),
        })
    }
}

// B3613's handler over the runtime's completion, queue and stream handles and the request policy settings.
#[must_use]
pub fn handler(
    state: &ServerState,
    runtime: &PassThroughRuntime,
    parts: &Collaborators,
) -> PassThroughHandler {
    let shared = &state.shared;
    let sections = &state.config.sections;
    let prep = RequestPrep::new(PassThroughDeps {
        hooks: Arc::clone(&parts.hooks),
        client_pool: Arc::new(SharedClientPool {
            client: shared.http.clone(),
        }),
        config: sections.passthrough_request_policies,
        logs: Arc::clone(&parts.logs),
        redactor: Arc::clone(&parts.redactor),
    });
    let deps = HandlerDeps {
        prep,
        sender: UpstreamSender {
            client: shared.http.clone(),
        },
        hooks: Arc::clone(&parts.hooks),
        headers: Arc::new(MergedCustomHeaders {
            timing: sections.detailed_timing,
        }),
        keepalive: Arc::new(CommentPingKeepalive),
        completion: Arc::clone(&runtime.completion),
        worker: Arc::clone(&runtime.streaming.queue),
        binder: runtime.binder(None),
        streaming: Arc::new(lifecycle(state, runtime, parts)),
        settings: HandlerSettings {
            keepalive: sections.assistant_keepalive.clone(),
            error_body_call_id: sections.error_body_call_id.clone(),
            logging_privacy: sections.logging_privacy,
        },
    };
    PassThroughHandler { deps }
}

// B3609's stream ports from the same runtime, so every family's streams log through one queue.
fn lifecycle(
    state: &ServerState,
    runtime: &PassThroughRuntime,
    parts: &Collaborators,
) -> StreamLifecycle {
    let streaming = &runtime.streaming;
    StreamLifecycle {
        tasks: runtime.tasks.clone(),
        router: Arc::clone(&streaming.router),
        passthrough: Arc::clone(&runtime.passthrough),
        route: Arc::<StreamLoggingRouter>::clone(&streaming.router),
        cost_injection: Arc::clone(&streaming.cost_injection),
        anthropic_partial_usage: Arc::clone(&streaming.partial_usage),
        failure_dispatch: Arc::<StreamFailures>::clone(&parts.failures),
        queue: Arc::clone(&streaming.queue),
        binder: runtime.binder(None),
        deferred: None,
        clock: Arc::clone(&parts.clock),
        cost_injection_enabled: state.config.sections.stream_usage_cost.enabled,
    }
}

// B3612's relay over the same hooks, logging objects and stream queue as the HTTP handler.
#[must_use]
pub fn websocket(
    state: &ServerState,
    runtime: &PassThroughRuntime,
    parts: &Collaborators,
) -> WebSocketRelay {
    WebSocketRelay::new(WebSocketDeps {
        hooks: Arc::clone(&parts.hooks),
        logs: Arc::clone(&parts.logs),
        worker: Arc::clone(&runtime.streaming.queue),
        completion: Arc::clone(&runtime.completion),
        binder: runtime.binder(None),
        connector: Arc::new(TungsteniteConnector {
            proxy: Arc::clone(&state.shared.http.policy),
        }),
        redactor: Arc::clone(&parts.redactor),
    })
}
