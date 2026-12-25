mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_error::parse::extract_facts;
use betterlite_error::status::status_error_class;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_failure::deployment::DeploymentFailureListener;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::class_name;
use chrono::{DateTime, FixedOffset};
use tokio::sync::OnceCell;

use crate::cost_service::NeverCounts;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::FailureLogging;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::pass_through_logging::response_costing::ResponseCostService;
use crate::passthrough_runtime::cost::B068Costs;
use crate::proxy_logging::deferred_stream::bill_partial_usage;
use crate::proxy_logging::failure_ports::dispatch::{
    FailureEntry, FailureListeners, StateRun, dispatch_on_state,
};
use crate::proxy_logging::failure_ports::logging::ProxyFailureLogging;
use crate::proxy_logging::failure_ports::runtime::{FailureRuntime, failure_runtime};
use crate::proxy_logging::state::route_hooks::post_call_failure_hook;
use crate::proxy_logging::state::{FailureCall as HookCall, ProxyLogging};
use crate::routing::cooldown_policy::listener::RouterFailures;
use crate::server::logging_start::SuccessInputsError;
use crate::sse_data_generator::types::StreamFailure;
use crate::state::ServerState;

// LiteLLM names a provider's exception after the openai SDK it raised through
const EXCEPTION_PROVIDER: &str = "openai";

// the runtime compiles its redaction patterns, so a route builds its exit once, on its first stepped request
pub(crate) type FailureSlot = Arc<OnceCell<Arc<FailureExit>>>;

// what a route needs to log a failed call: B10344's runtime over the one callback registry, the router's failure callbacks and the proxy's hooks
pub(crate) struct FailureExit {
    pub(crate) runtime: Arc<FailureRuntime>,
    pub(crate) listeners: FailureListeners,
    pub(crate) proxy_logging: Arc<ProxyLogging>,
    // _response_cost_calculator over the proxy's cost service; None when that service could not be built
    pub(crate) costs: Option<Arc<dyn ResponseCostService>>,
}

// what post_call_failure_hook reads besides the request's state
pub(crate) struct HookStep<'call> {
    pub(crate) data: &'call JsonMap,
    pub(crate) error: &'call ProxyHookError,
    pub(crate) key: &'call UserAPIKeyAuth,
    pub(crate) route: Option<&'call str>,
}

impl FailureExit {
    pub(crate) fn for_server(server: &ServerState) -> Result<Self, SuccessInputsError> {
        // the Router registers deployment_callback_on_failure among the failure callbacks, so a failed call cools its deployment
        let mut listeners: Vec<Arc<dyn DeploymentFailureListener>> = Vec::new();
        if let Some(failures) = RouterFailures::of_server(server) {
            listeners.push(Arc::new(failures));
        }
        let service = server.cost_service.service.as_ref().ok();
        let costs = service.map(|priced| -> Arc<dyn ResponseCostService> {
            Arc::new(B068Costs {
                service: Arc::clone(priced),
                counter: Arc::new(NeverCounts),
            })
        });
        Ok(Self {
            runtime: Arc::new(failure_runtime(server)?),
            listeners: Arc::new(listeners),
            proxy_logging: Arc::clone(&server.shared.proxy_logging),
            costs,
        })
    }

    // the request's own pre-call state as LiteLLM's logging object, which the failure hook logs a proxy-only error on
    pub(crate) fn logging(&self, state: &Arc<Mutex<LoggingState>>) -> Arc<dyn FailureLogging> {
        Arc::new(ProxyFailureLogging {
            state: Arc::clone(state),
            runtime: Arc::clone(&self.runtime),
        })
    }

    // the wrapper's except branch, awaited before the route answers; each handler's should_run_logging keeps it to once per request
    pub(crate) async fn log_call(&self, state: &Arc<Mutex<LoggingState>>, report: FailureReport) {
        let run = StateRun {
            runtime: Arc::clone(&self.runtime),
            listeners: Arc::clone(&self.listeners),
            state: Arc::clone(state),
        };
        dispatch_on_state(run, report, FailureEntry::Wrapper).await;
    }

    // _log_stream_failure_and_raise: the chunks seen so far bill their usage on the request's state, then the call step logs the failure
    pub(crate) async fn log_stream(
        &self,
        state: &Arc<Mutex<LoggingState>>,
        partial: Option<&Json>,
        failure: &StreamFailure,
        failed_at: DateTime<FixedOffset>,
    ) {
        if let Some(assembled) = partial {
            let mut locked = state.lock().unwrap_or_else(PoisonError::into_inner);
            bill_partial_usage(&mut locked, self.costs.as_deref(), assembled);
            drop(locked);
        }
        // the stream raised no provider response, so only the error's status classifies it
        let exception = call_exception(&failure.message, failure.status_code, &[]);
        let report = FailureReport {
            exception: Arc::new(exception),
            traceback: String::new(),
            start_time: None,
            end_time: Some(failed_at),
        };
        self.log_call(state, report).await;
    }

    // post_call_failure_hook over a copy of the request data, which still holds the request's logging object
    pub(crate) async fn hook(
        &self,
        step: HookStep<'_>,
        state: &Arc<Mutex<LoggingState>>,
    ) -> Option<HttpException> {
        let mut data = step.data.clone();
        let call = HookCall {
            request_data: &mut data,
            error: step.error,
            auth: step.key,
            key: FailureKey {
                request_route: step.route.map(str::to_owned),
                team_id: team_id(step.key).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: step.route,
            traceback: None,
            logging: Some(self.logging(state)),
        };
        Box::pin(post_call_failure_hook(&self.proxy_logging, call)).await
    }
}

// the LiteLLM class of the call's exception, which the failure payload, the metrics and the cooldown read
pub(crate) fn call_exception(
    message: &str,
    status: Option<u16>,
    upstream: &[u8],
) -> ExceptionFacts {
    let facts = extract_facts(upstream, status);
    let class = status_error_class(&facts, message, EXCEPTION_PROVIDER, None, None);
    let name = class.as_ref().map_or("Exception", class_name);
    failure_facts(name, message.to_owned(), status)
}
