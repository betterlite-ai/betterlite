pub mod errors;
pub mod hooks;
pub mod pipeline;
pub mod router_hop;
pub mod views;

mod tests;

use std::sync::Arc;

use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::router_passthrough::RouterPassthroughCalls;
use betterlite_server_passthrough::passthrough_processor::LlmPassthroughProcessor;

use self::errors::PassthroughErrors;
use self::hooks::ReplyHooksAdapter;
use self::pipeline::LlmPipeline;
use self::pipeline::direct::DirectParts;
use self::router_hop::RouterHop;
use self::views::RouteViews;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::executors::passthrough_ports;
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::app::inference::user_router::UserRouterSource;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

pub type LlmProcessor = LlmPassthroughProcessor<LlmPipeline, PassthroughErrors>;

// B7324's processor over the pipeline and its exception mapping, the router hop and the reply hooks, built once per server
pub struct LlmPipelinePorts {
    pub processor: Arc<LlmProcessor>,
    // None while no router is installed, as LiteLLM's llm_router is None then
    pub router_hop: Option<Arc<RouterHop>>,
    pub hooks: Arc<ReplyHooksAdapter>,
}

impl LlmPipelinePorts {
    pub fn new(state: &Arc<ServerState>) -> Result<Self, RouterCallsError> {
        let calls = router_calls(state)?;
        let shared = &state.shared;
        let hooks = Arc::new(ReplyHooksAdapter {
            proxy_logging: Arc::clone(&shared.proxy_logging),
        });
        let installed = shared.router_views.current().is_some();
        let router_hop = installed.then(|| {
            Arc::new(RouterHop {
                calls: RouterPassthroughCalls {
                    generic: Arc::clone(&calls.generic),
                },
            })
        });
        let processor = LlmPassthroughProcessor {
            processor: pipeline(state, &calls, &hooks)?,
            exceptions: PassthroughErrors {
                proxy_logging: Arc::clone(&shared.proxy_logging),
                notices: Arc::clone(&state.proxy_diagnostics.notices),
                redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                    .map_err(RouterCallsError::Redactor)?,
            },
        };
        Ok(Self {
            processor: Arc::new(processor),
            router_hop,
            hooks,
        })
    }
}

// The pipeline over the shared parts: the pre-call step, the router's pass-through call, the views and the direct call's pool
fn pipeline(
    state: &Arc<ServerState>,
    calls: &RouterCalls,
    hooks: &Arc<ReplyHooksAdapter>,
) -> Result<LlmPipeline, RouterCallsError> {
    let shared = &state.shared;
    let wiring =
        Slot::wiring(state).map_err(|source| RouterCallsError::Logging(Box::new(source)))?;
    let direct = DirectParts {
        http: shared.http.clone(),
        environment: shared.environment.clone(),
        ports: passthrough_ports(state)?,
        success: Some(Arc::clone(&wiring.success)),
    };
    Ok(LlmPipeline {
        state: Arc::clone(state),
        pre_call: pre_call_step(state),
        router: Arc::new(RouterPassthroughCalls {
            generic: Arc::clone(&calls.generic),
        }),
        views: Arc::new(RouteViews {
            views: Arc::clone(&shared.router_views),
        }),
        direct: Arc::new(direct),
        hooks: Arc::clone(hooks),
        users: Arc::new(UserRouterSource {
            state: Arc::clone(state),
        }),
    })
}
