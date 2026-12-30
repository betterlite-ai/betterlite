mod dispatch;
mod failures;
mod hooks;
mod preparation;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_server_ops::decisions_routes::routes::routes;
use betterlite_server_ops::decisions_routes::state::DecisionsRouteState;

use self::dispatch::RouterDecisions;
use self::failures::DecisionFailures;
use self::hooks::DecisionLogging;
use self::preparation::DecisionSetup;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::user_router::UserRouterSource;

// LiteLLM's proxy version, which the pre-call step, the success headers and the exception handler report
const VERSION: &str = env!("CARGO_PKG_VERSION");

// B8276's systemone and decisions paths over the pre-call step, route_request through RouterCalls, ProxyLogging's hooks and _handle_llm_api_exception
pub fn decisions_router(users: &Arc<UserRouterSource>, calls: &RouterCalls) -> Router {
    let state = &users.state;
    routes(DecisionsRouteState {
        preparation: Arc::new(DecisionSetup {
            step: pre_call_step(state),
        }),
        dispatch: Arc::new(RouterDecisions {
            users: Arc::clone(users),
            generic: Arc::clone(&calls.generic),
            decisions: Arc::clone(&calls.decisions),
        }),
        hooks: Arc::new(DecisionLogging {
            logging: Arc::clone(&state.shared.proxy_logging),
            tasks: state.shared.http.tracker.clone(),
        }),
        exception_handler: Arc::new(DecisionFailures {
            state: Arc::clone(state),
        }),
        timing: state.config.sections.detailed_timing,
    })
}
